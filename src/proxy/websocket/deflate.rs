//! RFC 7692 permessage-deflate negotiation and message payload transforms.
//! The relay owns the framing and calls each direction's inflater only for
//! compressed data, including continuations. Ping/Pong never enter the codec.
use std::{collections::VecDeque, io};

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use http::{header::SEC_WEBSOCKET_EXTENSIONS as EXT, HeaderMap, HeaderValue};

const TAIL: &[u8] = &[0, 0, 255, 255];
const WINDOW: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, Default)]
struct Parameters {
    client_reset: bool,
    server_reset: bool,
    client_bits: Option<u8>,
    server_bits: Option<u8>,
}

fn bits(value: &str) -> Option<u8> {
    // RFC 6455 allows token values to be quoted. RFC 7692 forbids leading zeros.
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    if value.starts_with('0') || !value.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|n| (8..=15).contains(n))
}

impl Parameters {
    fn parse(value: &str, offer: bool) -> Option<Self> {
        let mut parts = value.split(';').map(str::trim);
        if parts.next()? != "permessage-deflate" {
            return None;
        }
        let mut params = Self::default();
        for param in parts {
            let (key, value) = param
                .split_once('=')
                .map_or((param, None), |(k, v)| (k.trim(), Some(v.trim())));
            match (key, value) {
                ("client_no_context_takeover", None) if !params.client_reset => {
                    params.client_reset = true
                }
                ("server_no_context_takeover", None) if !params.server_reset => {
                    params.server_reset = true
                }
                ("server_max_window_bits", Some(v)) if params.server_bits.is_none() => {
                    params.server_bits = Some(bits(v)?)
                }
                ("client_max_window_bits", value) if params.client_bits.is_none() => {
                    params.client_bits = Some(match value {
                        Some(v) => bits(v)?,
                        None if offer => 15,
                        None => return None,
                    });
                }
                // Unknown parameters, duplicates and missing/unexpected values.
                _ => return None,
            }
        }
        Some(params)
    }

    fn permits(self, response: Self) -> bool {
        // The server must honor limits on its own compressor. The client's
        // proposed limits are hints, but a client window may only be selected
        // if the client offered that parameter (RFC 7692 §7.1).
        (!self.server_reset || response.server_reset)
            && self
                .server_bits
                .is_none_or(|max| response.server_bits.is_some_and(|n| n <= max))
            && (self.client_bits.is_some() || response.client_bits.is_none())
    }
}

pub(super) struct Offer(Vec<Parameters>);

/// Forward only supported alternatives, in preference order. A client offering
/// nothing usable can still upgrade with no extensions, as can an origin that
/// declines all offers.
pub(super) fn offer(request: &HeaderMap, upstream: &mut HeaderMap) -> Offer {
    upstream.remove(EXT);
    let mut offered = Vec::new();
    let mut wire = Vec::new();
    for header in request.get_all(EXT) {
        let Ok(value) = header.to_str() else { continue };
        for option in value.split(',').map(str::trim) {
            if let Some(params) = Parameters::parse(option, true) {
                offered.push(params);
                wire.push(option);
            }
        }
    }
    if !wire.is_empty() {
        // Every character came from an already validated HeaderValue.
        if let Ok(header) = HeaderValue::from_str(&wire.join(", ")) {
            upstream.insert(EXT, header);
        } else {
            offered.clear();
        }
    }
    Offer(offered)
}

impl Offer {
    pub(super) fn accept(
        &self,
        response: &HeaderMap,
        downstream: &mut HeaderMap,
    ) -> io::Result<Option<Negotiated>> {
        downstream.remove(EXT);
        let mut extensions = response.get_all(EXT).iter();
        let Some(header) = extensions.next() else {
            return Ok(None);
        };
        // An unsolicited extension, a second selection, or an invalid response
        // cannot be silently removed. The origin may already be using it.
        let params = header
            .to_str()
            .ok()
            .and_then(|s| Parameters::parse(s, false))
            .filter(|p| extensions.next().is_none() && self.0.iter().any(|o| o.permits(*p)))
            .ok_or_else(|| invalid("上游未按请求协商 WebSocket 压缩参数"))?;
        downstream.insert(EXT, header.clone());
        Ok(Some(Negotiated(params)))
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Negotiated(Parameters);

impl Negotiated {
    pub(super) fn takeover(self, outbound: bool) -> bool {
        !(if outbound {
            self.0.client_reset
        } else {
            self.0.server_reset
        })
    }

    pub(super) fn inflater(self, outbound: bool) -> Inflater {
        Inflater {
            stream: Decompress::new(false),
            history: VecDeque::new(),
            takeover: self.takeover(outbound),
        }
    }

    /// Encode a whole replacement message independently of the peer's history.
    /// Negotiating takeover permits but never requires using old references.
    /// After changing a compressed message with takeover, the relay must keep
    /// decoding the source stream and re-encode later messages in that direction.
    pub(super) fn compress(self, outbound: bool, data: &[u8]) -> io::Result<Vec<u8>> {
        let bits = if outbound {
            self.0.client_bits
        } else {
            self.0.server_bits
        }
        .unwrap_or(15);
        // flate2 accepts window sizes 9..=15. Stored blocks contain no back
        // references and therefore also satisfy an 8-bit negotiated window.
        let mut compressor = if bits == 8 {
            Compress::new(Compression::none(), false)
        } else {
            Compress::new_with_window_bits(Compression::fast(), false, bits)
        };
        let mut encoded = Vec::new();
        let mut buf = [0; 8192];
        loop {
            let written = compressor.total_out();
            let start = compressor.total_in() as usize;
            compressor.compress(&data[start..], &mut buf, FlushCompress::Sync)?;
            let n = (compressor.total_out() - written) as usize;
            encoded.extend_from_slice(&buf[..n]);
            if compressor.total_in() as usize == data.len() && n < buf.len() {
                break;
            }
            if n == 0 && compressor.total_in() as usize == start {
                return Err(invalid("WebSocket 压缩未完成"));
            }
        }
        if !encoded.ends_with(TAIL) {
            return Err(invalid("WebSocket 压缩尾部无效"));
        }
        encoded.truncate(encoded.len() - TAIL.len());
        Ok(encoded)
    }
}

pub(super) struct Inflater {
    stream: Decompress,
    history: VecDeque<u8>,
    takeover: bool,
}

impl Inflater {
    /// Feed an arbitrary slice of unmasked compressed data. Only the last slice
    /// of the final data frame sets fin. The callback can discard preview overflow
    /// without ever allocating the full message or losing compression history.
    pub(super) fn feed(
        &mut self,
        bytes: &[u8],
        fin: bool,
        mut emit: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        self.inflate(bytes, &mut emit)?;
        if fin {
            self.inflate(TAIL, &mut emit)?;
            // A raw inflater otherwise reports success for many truncated
            // streams. A final empty block must now terminate on a byte boundary
            // with no output. This block exists only inside the proxy.
            let end = [1, 0, 0, 255, 255];
            let (read, written) = (self.stream.total_in(), self.stream.total_out());
            if self
                .stream
                .decompress(&end, &mut [0; 1], FlushDecompress::Finish)?
                != Status::StreamEnd
                || self.stream.total_in() - read != end.len() as u64
                || self.stream.total_out() != written
            {
                return Err(invalid("WebSocket 压缩消息不完整"));
            }
            if !self.takeover {
                self.history.clear();
            }
            self.restart()?;
        }
        Ok(())
    }

    fn restart(&mut self) -> io::Result<()> {
        self.stream.reset(false);
        if !self.history.is_empty() {
            self.stream.set_dictionary(self.history.make_contiguous())?;
        }
        Ok(())
    }

    fn inflate(
        &mut self,
        mut bytes: &[u8],
        emit: &mut impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut buf = [0; 8192];
        loop {
            let (read, written) = (self.stream.total_in(), self.stream.total_out());
            let status = self
                .stream
                .decompress(bytes, &mut buf, FlushDecompress::Sync)?;
            let used = (self.stream.total_in() - read) as usize;
            let n = (self.stream.total_out() - written) as usize;
            bytes = &bytes[used..];
            if n != 0 {
                emit(&buf[..n])?;
                self.history
                    .drain(..(self.history.len() + n).saturating_sub(WINDOW));
                self.history.extend(&buf[..n]);
            }
            if status == Status::StreamEnd {
                // RFC 7692 §7.2.1 permits BFINAL blocks inside a message.
                self.restart()?;
            }
            if bytes.is_empty() && n < buf.len() {
                return Ok(());
            }
            if used == 0 && n == 0 {
                return Err(invalid("WebSocket 解压失败"));
            }
        }
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extensions(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(EXT, HeaderValue::from_str(value).unwrap());
        headers
    }

    fn decode(stream: &mut Inflater, message: &[u8]) -> io::Result<Vec<u8>> {
        let mut output = Vec::new();
        stream.feed(message, true, |chunk| {
            output.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(output)
    }

    #[test]
    fn browser_offer_filters_unsupported_extensions_and_can_fall_back() {
        let mut request = extensions(
            "unknown, permessage-deflate; bad, permessage-deflate; server_max_window_bits=10",
        );
        request.append(
            EXT,
            HeaderValue::from_static("permessage-deflate; client_max_window_bits"),
        );
        let mut upstream = request.clone();
        let offer = offer(&request, &mut upstream);
        assert_eq!(upstream[EXT], "permessage-deflate; server_max_window_bits=10, permessage-deflate; client_max_window_bits");
        let response = extensions("permessage-deflate; server_max_window_bits=12; client_max_window_bits=\"11\"; server_no_context_takeover");
        let mut downstream = HeaderMap::new();
        let choice = offer.accept(&response, &mut downstream).unwrap().unwrap();
        assert_eq!(response[EXT], downstream[EXT]);
        assert!(choice.takeover(true));
        assert!(!choice.takeover(false));
        assert_eq!(choice.0.client_bits, Some(11));
        assert!(offer
            .accept(&HeaderMap::new(), &mut downstream)
            .unwrap()
            .is_none());
        assert!(!downstream.contains_key(EXT));
    }

    #[test]
    fn invalid_options_cannot_be_used_or_silently_accepted() {
        let mut upstream = HeaderMap::new();
        let mut downstream = HeaderMap::new();
        let denied = offer(
            &extensions("permessage-deflate; server_max_window_bits, x-other"),
            &mut upstream,
        );
        assert!(!upstream.contains_key(EXT));
        assert!(denied
            .accept(&extensions("permessage-deflate"), &mut downstream)
            .is_err());
        let allowed = offer(&extensions("permessage-deflate"), &mut upstream);
        for invalid in [
            "x-unknown",
            "permessage-deflate, permessage-deflate",
            "permessage-deflate; server_no_context_takeover; server_no_context_takeover",
            "permessage-deflate; client_no_context_takeover=1",
            "permessage-deflate; server_max_window_bits=09",
            "permessage-deflate; server_max_window_bits=+9",
            "permessage-deflate; server_max_window_bits=7",
            "permessage-deflate; server_max_window_bits=16",
            "permessage-deflate; client_max_window_bits=12",
            "permessage-deflate; client_max_window_bits",
        ] {
            assert!(
                allowed
                    .accept(&extensions(invalid), &mut downstream)
                    .is_err(),
                "{invalid}"
            );
            assert!(!downstream.contains_key(EXT));
        }
        let mut duplicate = extensions("permessage-deflate");
        duplicate.append(EXT, HeaderValue::from_static("permessage-deflate"));
        assert!(allowed.accept(&duplicate, &mut downstream).is_err());
    }

    #[test]
    fn server_constraints_are_mandatory_but_client_proposals_are_hints() {
        let request = extensions("permessage-deflate; client_max_window_bits=9; client_no_context_takeover; server_max_window_bits=10; server_no_context_takeover");
        let offered = offer(&request, &mut HeaderMap::new());
        let accept = |value| offered.accept(&extensions(value), &mut HeaderMap::new());
        assert!(accept("permessage-deflate; server_max_window_bits=10").is_err());
        assert!(accept("permessage-deflate; server_no_context_takeover").is_err());
        assert!(accept(
            "permessage-deflate; server_max_window_bits=11; server_no_context_takeover"
        )
        .is_err());
        let params = accept("permessage-deflate; server_max_window_bits=9; server_no_context_takeover; client_max_window_bits=12").unwrap().unwrap();
        assert!(params.takeover(true));
        assert!(!params.takeover(false));
    }

    // Interoperability vectors from RFC 7692 §7.2.3, independent of our encoder.
    const HELLO: &[u8] = &[0xf2, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0];
    const AGAIN: &[u8] = &[0xf2, 0, 0x11, 0, 0];

    #[test]
    fn rfc_vectors_work_across_arbitrary_fragments_and_context_takeover() {
        for &message in &[
            HELLO,
            &[0, 5, 0, 0xfa, 0xff, 72, 101, 108, 108, 111, 0],
            &[0xf3, 0x48, 0xcd, 0xc9, 0xc9, 7, 0, 0],
            &[0xf2, 0x48, 5, 0, 0, 0, 0xff, 0xff, 0xca, 0xc9, 0xc9, 7, 0],
        ] {
            let mut stream = Negotiated(Parameters::default()).inflater(true);
            let mut initial = Vec::new();
            for byte in message.chunks(1) {
                stream
                    .feed(byte, false, |chunk| {
                        initial.extend_from_slice(chunk);
                        Ok(())
                    })
                    .unwrap();
            }
            initial.extend(decode(&mut stream, &[]).unwrap());
            assert_eq!(initial, b"Hello");
            assert_eq!(decode(&mut stream, &[0]).unwrap(), b"");
            assert_eq!(decode(&mut stream, AGAIN).unwrap(), b"Hello");
        }
    }

    #[test]
    fn no_takeover_forgets_prior_data_and_truncation_is_detected() {
        let params = Negotiated(Parameters {
            client_reset: true,
            ..Default::default()
        });
        let mut stream = params.inflater(true);
        assert_eq!(decode(&mut stream, HELLO).unwrap(), b"Hello");
        assert!(decode(&mut stream, AGAIN).is_err());
        for length in 0..HELLO.len() {
            assert!(
                decode(&mut params.inflater(false), &HELLO[..length]).is_err(),
                "{length}"
            );
        }
        assert!(decode(&mut params.inflater(false), &[0xff, 0xff]).is_err());
    }

    #[test]
    fn edited_messages_round_trip_at_every_window_size_even_with_an_existing_dictionary() {
        let mut n = 42_u32;
        let binary: Vec<u8> = (0..65_536)
            .map(|_| {
                n = n.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (n >> 24) as u8
            })
            .collect();
        for bits in 8..=15 {
            let params = Negotiated(Parameters {
                client_bits: Some(bits),
                ..Default::default()
            });
            let mut peer = params.inflater(true);
            assert_eq!(decode(&mut peer, HELLO).unwrap(), b"Hello");
            for data in [
                &b""[..],
                "修改后的数据".as_bytes(),
                &binary,
                &vec![b'x'; 131_072],
            ] {
                let wire = params.compress(true, data).unwrap();
                let decoded = decode(&mut peer, &wire).unwrap();
                assert_eq!(decoded.len(), data.len());
                assert_eq!(decoded, data);
            }
        }
    }

    #[test]
    fn discarding_large_preview_keeps_the_remote_dictionary_for_later_messages() {
        let params = Negotiated(Parameters::default());
        let mut stream = params.inflater(false);
        let mut source = Compress::new(Compression::default(), false);
        let mut send = |plain: &[u8]| {
            let mut bytes = Vec::with_capacity(plain.len() * 2 + 32);
            source
                .compress_vec(plain, &mut bytes, FlushCompress::Sync)
                .unwrap();
            assert!(bytes.ends_with(TAIL));
            bytes.truncate(bytes.len() - 4);
            bytes
        };
        let plain = b"history matters for the next message".repeat(32_768);
        let mut count = 0;
        stream
            .feed(&send(&plain), true, |chunk| {
                count += chunk.len();
                Ok(())
            })
            .unwrap();
        assert_eq!(count, plain.len());
        assert_eq!(stream.history.len(), WINDOW);
        let expected = &plain[plain.len() - 1024..];
        let next = send(expected);
        assert!(decode(&mut params.inflater(false), &next).is_err());
        assert_eq!(decode(&mut stream, &next).unwrap(), expected);
    }
}
