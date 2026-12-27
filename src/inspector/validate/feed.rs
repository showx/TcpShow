//! Offline RSS 2.0 and Atom 1.0 checks. Only inspect a tag within its actual
//! namespace and parent. Embedded markup and extensions are never fetched.
use super::Issue;
use reqwest::Url;
use std::collections::HashSet;
use time::format_description::well_known::{Rfc2822, Rfc3339};
use time::OffsetDateTime;
use xml::common::{Position, TextPosition};
use xml::reader::{ParserConfig2, XmlEvent};

const MAX: usize = 100;

#[derive(Clone, Copy, PartialEq)]
enum Ns {
    Rss,
    Atom,
    Xhtml,
    Other,
}

struct Node {
    pos: TextPosition,
    ns: Ns,
    tag: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<Node>,
}

fn error(pos: TextPosition, message: impl Into<String>) -> Issue {
    Issue::error(pos.row as usize + 1, pos.column as usize + 1, message)
}

impl Node {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    fn children(&self) -> impl Iterator<Item = &Node> {
        self.children.iter().filter(|node| node.ns == self.ns)
    }

    fn get(&self, name: &str) -> Option<&Node> {
        self.children().find(|node| node.tag == name)
    }

    fn fail(&self, issues: &mut Vec<Issue>, message: impl Into<String>) {
        if issues.len() < MAX {
            issues.push(error(self.pos, message));
        }
    }

    fn warn(&self, issues: &mut Vec<Issue>, message: impl Into<String>) {
        if issues.len() < MAX {
            issues.push(Issue::warning(
                self.pos.row as usize + 1,
                self.pos.column as usize + 1,
                message,
            ));
        }
    }

    fn structure(
        &self,
        issues: &mut Vec<Issue>,
        required: &[&str],
        optional: &[&str],
        multiple: &[&str],
    ) {
        if !self.text.trim().is_empty() {
            self.fail(issues, format!("{} 中不能直接放置文本", self.tag));
        }
        let mut seen = HashSet::new();
        for child in self.children() {
            let name = child.tag.as_str();
            if multiple.contains(&name) {
                continue;
            }
            if required.contains(&name) || optional.contains(&name) {
                if !seen.insert(name) {
                    child.fail(issues, format!("{} 中的 {name} 只能出现一次", self.tag));
                }
            } else {
                child.fail(
                    issues,
                    format!("{} 中不应出现 {name}，扩展元素需使用独立命名空间", self.tag),
                );
            }
        }
        for name in required {
            if !seen.contains(name) {
                self.fail(issues, format!("{} 缺少必需元素 {name}", self.tag));
            }
        }
    }
}

// Reject real DTDs before the parser can process entities. A literal DOCTYPE
// inside a description's CDATA, an XML comment or a PI is harmless.
pub(super) fn doctype(source: &str) -> Option<usize> {
    let mut rest = source;
    while let Some(i) = rest.find('<') {
        rest = &rest[i..];
        let end = if rest.starts_with("<!--") {
            "-->"
        } else if rest.starts_with("<![CDATA[") {
            "]]>"
        } else if rest.starts_with("<?") {
            "?>"
        } else if rest.starts_with("<!DOCTYPE") {
            return Some(source.len() - rest.len());
        } else {
            rest = &rest[1..];
            continue;
        };
        rest = rest.split_once(end)?.1;
    }
    None
}

fn parse(source: &str) -> Result<Node, Issue> {
    if source.len() > 2 * 1024 * 1024 {
        return Err(Issue::error(1, 1, "Feed 超过 2 MiB"));
    }
    if let Some(i) = doctype(source) {
        let prefix = &source[..i];
        return Err(Issue::error(
            prefix.matches('\n').count() + 1,
            prefix.rsplit('\n').next().unwrap_or("").chars().count() + 1,
            "Feed 校验禁用 DOCTYPE 和外部实体",
        ));
    }
    let mut reader = ParserConfig2::new()
        .override_encoding(Some(xml::Encoding::Utf8))
        .allow_multiple_root_elements(false)
        .max_name_length(1024)
        .max_attributes(128)
        .max_attribute_length(65536)
        .max_entity_expansion_depth(1)
        .max_entity_expansion_length(4096)
        .create_reader(source.as_bytes());
    let mut stack = Vec::<Node>::new();
    let mut root = None;
    let mut count = 0;
    loop {
        match reader.next().map_err(|e| error(e.position(), e.msg()))? {
            XmlEvent::StartElement {
                name,
                attributes,
                namespace,
            } => {
                // With no prolog or leading whitespace, xml-rs reports the
                // first start tag at its closing bracket.
                let pos = if count == 0
                    && source.starts_with('<')
                    && !source.starts_with("<?")
                    && !source.starts_with("<!")
                {
                    TextPosition::new()
                } else {
                    reader.position()
                };
                count += 1;
                if stack.len() >= 64 || count > 50_000 {
                    return Err(error(pos, "Feed 超过 64 层或 50,000 个元素，已停止校验"));
                }
                if namespace.0.len() > 128
                    || namespace
                        .0
                        .iter()
                        .map(|(name, uri)| name.len() + uri.len())
                        .sum::<usize>()
                        > 16384
                {
                    return Err(error(pos, "Feed 的命名空间声明过多或过长"));
                }
                let ns = match name.namespace.as_deref() {
                    None | Some("") => Ns::Rss,
                    Some("http://www.w3.org/2005/Atom") => Ns::Atom,
                    Some("http://www.w3.org/1999/xhtml") => Ns::Xhtml,
                    _ => Ns::Other,
                };
                let attrs = attributes
                    .into_iter()
                    .filter(|a| a.name.namespace.is_none())
                    .map(|a| (a.name.local_name, a.value))
                    .collect();
                stack.push(Node {
                    pos,
                    ns,
                    tag: name.local_name,
                    attrs,
                    text: String::new(),
                    children: Vec::new(),
                });
            }
            XmlEvent::Characters(text) | XmlEvent::CData(text) | XmlEvent::Whitespace(text) => {
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&text);
                }
            }
            XmlEvent::EndElement { .. } => {
                let node = stack
                    .pop()
                    .ok_or_else(|| error(reader.position(), "没有对应的起始标签"))?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            XmlEvent::EndDocument => {
                return root.ok_or_else(|| Issue::error(1, 1, "Feed 缺少根元素"))
            }
            _ => {}
        }
    }
}

// Atom links allow IRI references. Resolve only for syntax validation;
// reqwest's URL value parser neither resolves DNS nor opens connections.
fn link(s: &str, relative: bool) -> bool {
    if s.is_empty()
        || s.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\')
        || s.match_indices('%').any(|(i, _)| {
            !s.as_bytes()
                .get(i + 1..i + 3)
                .is_some_and(|p| p.iter().all(u8::is_ascii_hexdigit))
        })
    {
        return false;
    }
    if let Some((scheme, rest)) = s.split_once(':') {
        if (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
            && !rest
                .strip_prefix("//")
                .is_some_and(|tail| !tail.is_empty() && !tail.starts_with(['/', '#', '?']))
        {
            return false;
        }
    }
    if relative {
        Url::parse("https://feed.invalid/")
            .and_then(|u| u.join(s))
            .is_ok()
    } else {
        Url::parse(s).is_ok()
    }
}

fn rss(root: &Node, issues: &mut Vec<Issue>) {
    if root.attr("version") != Some("2.0") {
        root.fail(issues, "rss 的 version 必须为 2.0");
    }
    root.structure(issues, &["channel"], &[], &[]);
    let Some(channel) = root.get("channel") else {
        return;
    };
    channel.structure(
        issues,
        &["title", "link", "description"],
        &[
            "language",
            "copyright",
            "managingEditor",
            "webMaster",
            "pubDate",
            "lastBuildDate",
            "generator",
            "docs",
            "cloud",
            "ttl",
            "image",
            "rating",
            "textInput",
            "skipHours",
            "skipDays",
        ],
        &["category", "item"],
    );
    let mut ids = HashSet::new();
    for parent in std::iter::once(channel).chain(channel.children()) {
        if issues.len() >= MAX {
            return;
        }
        match parent.tag.as_str() {
            "channel" => {}
            "item" => {
                parent.structure(
                    issues,
                    &[],
                    &[
                        "title",
                        "link",
                        "description",
                        "author",
                        "comments",
                        "enclosure",
                        "guid",
                        "pubDate",
                        "source",
                    ],
                    &["category"],
                );
                if parent.get("title").is_none() && parent.get("description").is_none() {
                    parent.fail(issues, "item 至少需要 title 或 description");
                }
            }
            "image" => parent.structure(
                issues,
                &["url", "title", "link"],
                &["width", "height", "description"],
                &[],
            ),
            "textInput" => {
                parent.structure(issues, &["title", "description", "name", "link"], &[], &[])
            }
            _ => continue,
        }
        for c in parent.children() {
            let text = c.text.trim();
            match c.tag.as_str() {
                "title" | "description" | "name" if text.is_empty() => {
                    c.fail(issues, format!("{} 不能为空", c.tag))
                }
                "link" | "url" | "docs" | "comments" if !link(text, false) => {
                    c.fail(issues, format!("{} 需要完整 URL", c.tag))
                }
                "pubDate" | "lastBuildDate" if OffsetDateTime::parse(text, &Rfc2822).is_err() => {
                    c.fail(issues, format!("{} 应为 RFC 822 日期并包含时区", c.tag))
                }
                "ttl" if text.parse::<u64>().is_err() => c.fail(issues, "ttl 应为非负整数分钟"),
                "guid" => {
                    if text.is_empty() {
                        c.fail(issues, "guid 不能为空");
                    } else if !ids.insert(text) {
                        c.warn(issues, "多个 item 使用了相同的 guid");
                    }
                    match c.attr("isPermaLink") {
                        None | Some("true") if !link(text, false) => c.fail(
                            issues,
                            "guid 需要完整链接，普通标识请设置 isPermaLink=\"false\"",
                        ),
                        None | Some("true" | "false") => {}
                        _ => c.fail(issues, "isPermaLink 应为 true 或 false"),
                    }
                }
                "source" if !c.attr("url").is_some_and(|s| link(s, false)) => {
                    c.fail(issues, "source 需要有效的 url 属性")
                }
                "enclosure" => {
                    if !c.attr("url").is_some_and(|s| {
                        link(s, false)
                            && s.split_once(':').is_some_and(|(scheme, _)| {
                                scheme.eq_ignore_ascii_case("http")
                                    || scheme.eq_ignore_ascii_case("https")
                            })
                    }) {
                        c.fail(issues, "enclosure 需要 HTTP(S) url");
                    }
                    if c.attr("length")
                        .and_then(|s| s.parse::<u64>().ok())
                        .is_none()
                    {
                        c.fail(issues, "enclosure 需要非负整数 length");
                    }
                    if !c.attr("type").is_some_and(mime) {
                        c.fail(issues, "enclosure 需要有效的 MIME type");
                    }
                }
                _ => {}
            }
        }
    }
}

fn mime(s: &str) -> bool {
    s.split_once('/').is_some_and(|(a, b)| {
        !a.is_empty() && !b.is_empty() && !b.contains('/') && !s.contains(char::is_whitespace)
    })
}

fn atom_time(s: &str) -> Option<OffsetDateTime> {
    if s.as_bytes().get(10) != Some(&b'T') || s.ends_with('z') {
        return None;
    }
    OffsetDateTime::parse(s, &Rfc3339).ok()
}

fn atom_meta(node: &Node, issues: &mut Vec<Issue>) {
    let entry = node.tag == "entry";
    let feed = node.tag == "feed";
    if entry {
        node.structure(
            issues,
            &["id", "title", "updated"],
            &["content", "published", "rights", "source", "summary"],
            &["author", "category", "contributor", "link"],
        );
    } else {
        let required: &[&str] = if feed {
            &["id", "title", "updated"]
        } else {
            &[]
        };
        let multiple: &[&str] = if feed {
            &["author", "category", "contributor", "link", "entry"]
        } else {
            &["author", "category", "contributor", "link"]
        };
        node.structure(
            issues,
            required,
            &[
                "generator",
                "icon",
                "logo",
                "rights",
                "subtitle",
                "id",
                "title",
                "updated",
            ],
            multiple,
        );
    }
    let mut alternates = HashSet::new();
    let mut self_links = 0;
    let mut needs_summary = false;
    let mut entries = false;
    for c in node.children() {
        if issues.len() >= MAX {
            return;
        }
        let text = c.text.trim();
        if c.tag == "entry" {
            entries = true;
            continue;
        }
        if feed && entries {
            c.fail(issues, "feed 元数据应放在 entry 之前");
        }
        match c.tag.as_str() {
            "author" | "contributor" => {
                c.structure(issues, &["name"], &["email", "uri"], &[]);
                if let Some(name) = c.get("name").filter(|v| v.text.trim().is_empty()) {
                    name.fail(issues, "作者或贡献者的 name 不能为空");
                }
                if let Some(uri) = c.get("uri").filter(|v| !link(v.text.trim(), true)) {
                    uri.fail(issues, "作者或贡献者的 uri 无效");
                }
            }
            "id" if !link(text, false) => c.fail(issues, "Atom id 需要绝对 IRI，例如 urn:uuid:…"),
            "logo" | "icon" if !link(text, true) => {
                c.fail(issues, format!("{} 需要有效的链接", c.tag))
            }
            "updated" | "published" if atom_time(text).is_none() => c.fail(
                issues,
                format!("{} 应为 RFC 3339 日期，例如 2025-01-01T00:00:00Z", c.tag),
            ),
            "category" if c.attr("term").is_none_or(|s| s.trim().is_empty()) => {
                c.fail(issues, "category 缺少 term")
            }
            "link" => {
                if !c.attr("href").is_some_and(|s| link(s, true)) {
                    c.fail(issues, "link 需要有效的 href");
                }
                match c.attr("rel").unwrap_or("alternate") {
                    "alternate" => {
                        let key = (
                            c.attr("type").unwrap_or("").to_ascii_lowercase(),
                            c.attr("hreflang").unwrap_or("").to_ascii_lowercase(),
                        );
                        if !alternates.insert(key) {
                            c.fail(issues, "alternate 链接的 type 和 hreflang 组合重复");
                        }
                    }
                    "self" => self_links += 1,
                    _ => {}
                }
            }
            "source" if entry => atom_meta(c, issues),
            "title" | "subtitle" | "rights" | "summary" | "content" => {
                let kind = c.attr("type").unwrap_or("text").to_ascii_lowercase();
                if c.tag == "content" {
                    if let Some(src) = c.attr("src") {
                        needs_summary = true;
                        if !link(src, true) {
                            c.fail(issues, "content 的 src 链接无效");
                        }
                        if !text.is_empty() || !c.children.is_empty() {
                            c.fail(issues, "使用 src 的 content 必须为空");
                        }
                        continue;
                    }
                }
                if kind == "xhtml" {
                    if !text.is_empty()
                        || !matches!(c.children.as_slice(),[div] if div.ns==Ns::Xhtml && div.tag=="div")
                    {
                        c.fail(issues, "type=\"xhtml\" 需要一个 XHTML 命名空间中的 div");
                    }
                } else if matches!(kind.as_str(), "text" | "html")
                    || (c.tag == "content" && kind.starts_with("text/"))
                {
                    if !c.children.is_empty() {
                        c.fail(issues, format!("{} 中的标记需要转义，或改用 XHTML", c.tag));
                    }
                    if c.tag == "title" && text.is_empty() {
                        c.warn(issues, "建议填写非空 title");
                    }
                } else if c.tag != "content" || !mime(&kind) {
                    c.fail(issues, format!("{} 的 type 属性无效", c.tag));
                } else if !kind.ends_with("/xml") && !kind.ends_with("+xml") {
                    use base64::{engine::general_purpose::STANDARD, Engine};
                    needs_summary = true;
                    if !c.children.is_empty()
                        || STANDARD
                            .decode(
                                text.bytes()
                                    .filter(|b| !b.is_ascii_whitespace())
                                    .collect::<Vec<_>>(),
                            )
                            .is_err()
                    {
                        c.fail(issues, "二进制 content 需要有效的 Base64 编码");
                    }
                }
            }
            _ => {}
        }
    }
    if feed && self_links != 1 {
        node.warn(issues, "建议在 feed 中提供一个 rel=\"self\" 的 link");
    }
    if entry && node.get("content").is_none() && alternates.is_empty() {
        node.fail(issues, "没有 content 的 entry 需要 alternate 链接");
    }
    if entry && needs_summary && node.get("summary").is_none() {
        node.fail(issues, "外部或二进制 content 需要 summary");
    }
}

fn atom(root: &Node, issues: &mut Vec<Issue>) {
    atom_meta(root, issues);
    let has_author = root.get("author").is_some();
    if root.tag == "entry" {
        if !has_author && root.get("source").and_then(|s| s.get("author")).is_none() {
            root.fail(issues, "entry 或其 source 中缺少 author");
        }
        return;
    }
    let mut versions = HashSet::new();
    let mut entries = 0;
    for item in root.children().filter(|c| c.tag == "entry") {
        if issues.len() >= MAX {
            return;
        }
        entries += 1;
        atom_meta(item, issues);
        if !has_author && item.get("author").is_none() {
            item.fail(issues, "feed 没有 author 时，每个 entry 都需要 author");
        }
        if let (Some(id), Some(updated)) = (
            item.get("id"),
            item.get("updated").and_then(|t| atom_time(t.text.trim())),
        ) {
            if !versions.insert((id.text.trim(), updated)) {
                id.warn(issues, "多个 entry 的 id 与 updated 均相同，建议核对版本");
            }
        }
    }
    if entries == 0 && !has_author {
        root.fail(issues, "没有 entry 的 feed 需要 author");
    }
}

pub(super) fn check(source: &str) -> Vec<Issue> {
    let root = match parse(source) {
        Ok(root) => root,
        Err(issue) => return vec![issue],
    };
    let mut issues = Vec::new();
    match (root.ns, root.tag.as_str()) {
        (Ns::Rss, "rss") => rss(&root, &mut issues),
        (Ns::Atom, "feed" | "entry") => atom(&root, &mut issues),
        (_, "feed" | "entry") => root.fail(
            &mut issues,
            "Atom 1.0 需要命名空间 http://www.w3.org/2005/Atom",
        ),
        _ => root.fail(
            &mut issues,
            "需要 RSS 2.0 的 rss 或 Atom 1.0 的 feed、entry 根元素",
        ),
    }
    issues.sort_by_key(|i| (i.line, i.column));
    issues
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD:&str="<feed xmlns='http://www.w3.org/2005/Atom'><title>Feed</title><id>urn:test:feed</id><updated>2024-02-29T12:00:00Z</updated><link rel='self' href='https://example.test/feed'/>";
    const ENTRY:&str="<entry><title>One</title><id>urn:test:one</id><updated>2024-01-01T14:00:00+02:00</updated><link href='../one'/></entry>";

    #[test]
    fn rss_dates_extensions_cdata_and_non_permalink_ids() {
        let doc = r#"<rss version="2.0" xmlns:ext="urn:extension">
        <channel><title>News</title><link>https://example.test/新闻</link>
        <description><![CDATA[<!DOCTYPE html><p>Brief</p>]]></description>
        <lastBuildDate>Sat, 07 Sep 2002 00:00:01 GMT</lastBuildDate>
        <item><description>First &amp; second</description><guid isPermaLink="false">1</guid>
            <ext:title>Other</ext:title>
            <enclosure url="https://example.test/media" type="audio/mpeg" length="18"/>
        </item></channel></rss>"#;
        assert!(check(doc).is_empty());
    }

    #[test]
    fn rss_required_duplicate_and_invalid_fields_point_to_tags() {
        let doc="<rss version='1.0'>\n<channel>\n  <title>旧</title>\n  <title>重复</title>\n  <link>not a URL</link>\n  <item><guid>bad</guid><pubDate>yesterday</pubDate></item>\n</channel></rss>";
        let list = check(doc);
        for (name, line, col) in [
            ("version", 1, 1),
            ("description", 2, 1),
            ("title", 4, 3),
            ("URL", 5, 3),
            ("item", 6, 3),
            ("guid", 6, 9),
            ("pubDate", 6, 25),
        ] {
            let found = list
                .iter()
                .find(|i| i.message.contains(name))
                .unwrap_or_else(|| panic!("{name}"));
            assert_eq!((found.line, found.column), (line, col), "{name}");
        }
    }

    #[test]
    fn atom_distinct_versions_and_inherited_authors() {
        let changed = ENTRY.replace("14:00:00", "16:00:00");
        let doc = format!("{HEAD}<author><name>A</name></author>{ENTRY}{changed}</feed>");
        assert!(check(&doc).is_empty());
        let same = doc.replace("16:00:00", "14:00:00");
        assert_eq!(check(&same).len(), 1);
        let individual = ENTRY.replace("<entry>", "<entry><author><name>A</name></author>");
        assert!(check(&format!("{HEAD}{individual}</feed>")).is_empty());
    }

    #[test]
    fn atom_namespace_links_external_summary_and_author() {
        let doc=format!("{HEAD}\n<entry><id>bad</id><updated>2024-01-01t12:00:00z</updated>\n<link href='https://'/><link href='.' rel='alternate'/>\n<content src='post'>inline</content></entry></feed>");
        let list = check(&doc);
        for problem in [
            "title",
            "IRI",
            "RFC 3339",
            "href",
            "alternate",
            "src",
            "summary",
            "author",
        ] {
            assert!(
                list.iter().any(|i| i.message.contains(problem)),
                "{problem}"
            );
        }
        assert!(check("<feed/>")[0].message.contains("命名空间"));
        let entry=ENTRY.replace("<entry>","<entry xmlns='http://www.w3.org/2005/Atom'><source><author><name>源</name></author></source>");
        assert!(check(&entry).is_empty());
    }

    #[test]
    fn namespaced_atom_xhtml_and_binary_content_are_checked_in_context() {
        let doc = r#"<a:entry xmlns:a="http://www.w3.org/2005/Atom">
           <a:title type="xhtml"><div xmlns="http://www.w3.org/1999/xhtml">Hello <b>World</b></div></a:title>
           <a:id>tag:example.test,2026:abc</a:id>
           <a:updated>2026-02-25T00:00:00.123Z</a:updated>
           <a:author><a:name>Test</a:name></a:author>
           <a:content type="application/octet-stream">AQID</a:content>
           <a:summary>Bytes</a:summary>
        </a:entry>"#;
        assert!(check(doc).is_empty());
        let bad = doc
            .replace("AQID", "!")
            .replace("http://www.w3.org/1999/xhtml", "urn:other");
        let list = check(&bad);
        assert_eq!(list.len(), 2);
        assert!(list[0].message.contains("XHTML"));
        assert!(list[1].message.contains("Base64"));
    }

    #[test]
    fn rss_duplicate_guid_bad_enclosure_and_foreign_extensions() {
        let doc = r#"<rss version="2.0" xmlns:media="urn:extension"><channel>
        <title>Title</title><description>Desc</description><link>https://example.test/</link>
        <item><title>One</title><guid isPermaLink="false">1</guid></item>
        <item><media:title>Two</media:title><guid isPermaLink="false">1</guid>
        <enclosure length="-1" type="audio" url="file:///tmp/song"/></item></channel></rss>"#;
        let list = check(doc);
        for name in ["item 至少", "guid", "HTTP(S)", "length", "MIME"] {
            assert!(list.iter().any(|i| i.message.contains(name)), "{name}");
        }
    }

    #[test]
    fn rejects_declared_entities_and_caps_xml_depth_and_issue_count() {
        let doc =
            "<?xml version='1.0'?>\n <!DOCTYPE rss SYSTEM 'https://example.test/unused'>\n<rss/>";
        let result = check(doc);
        assert_eq!(result.len(), 1);
        assert_eq!((result[0].line, result[0].column), (2, 2));
        assert!(result[0].message.contains("DOCTYPE"));
        assert_eq!(check("<rss>\n</feed>")[0].line, 2);
        assert!(check(&"<node>".repeat(70))[0].message.contains("64"));
        assert_eq!(
            check(&format!("<rss>{}</rss>", "<bad/>".repeat(500))).len(),
            MAX
        );
    }
}
