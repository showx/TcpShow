//! Read Java serialization as a bounded sequence of plain data. Nothing from
//! the imported file is ever handed to ObjectInputStream, a JVM or a process.
use super::*;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

pub(super) fn write(store: &Store, ids: &[u64], out: &mut File) -> Result<usize> {
    // Only the obsolete *writer* depends on Charles. The input is an archive
    // created from our own typed HTTP fields, without opaque serialized flows.
    let bin = Path::new("/Applications/Charles.app/Contents/MacOS/Charles");
    ensure!(
        bin.is_file(),
        "写入旧版 .chls 需要本机安装 Charles，请改用 .chlz"
    );
    let dir = tempfile::tempdir()?;
    let input = dir.path().join("records.chlz");
    let output = dir.path().join("records.chls");
    let count = archive::write(store, ids, &mut File::create(&input)?)?;
    let mut child = Command::new(bin)
        .arg("convert")
        .arg(&input)
        .arg(&output)
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "Charles 无法写入旧版会话，请改用 .chlz");
            break;
        }
        if start.elapsed() > Duration::from_secs(90) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Charles 转换超时")
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    let mut file = File::open(output).context("Charles 未生成 .chls 文件")?;
    let mut head = [0u8; 4];
    file.read_exact(&mut head)?;
    ensure!(
        head == [0xac, 0xed, 0, 5] && file.metadata()?.len() <= LIMIT,
        "旧版 Charles 文件无效或过大"
    );
    out.write_all(&head)?;
    std::io::copy(&mut file, out)?;
    Ok(count)
}
#[derive(Default, Copy, Clone)]
enum Value<'a> {
    #[default]
    Null,
    Ref(usize),
    Int(i64),
    Block(&'a [u8]),
}
struct Class<'a> {
    name: &'a str,
    flags: u8,
    height: usize,
    fields: Vec<(u8, &'a str)>,
    parent: Option<Rc<Class<'a>>>,
}
#[derive(Default)]
struct Object<'a> {
    fields: Vec<(&'a str, Value<'a>)>,
    extra: Vec<Value<'a>>,
}
impl<'a> Object<'a> {
    fn get(&self, name: &str) -> Value<'a> {
        self.fields
            .iter()
            .rev()
            .find(|(key, _)| *key == name)
            .map(|(_, v)| *v)
            .unwrap_or_default()
    }
    fn num(&self, name: &str) -> Option<i64> {
        if let Value::Int(n) = self.get(name) {
            Some(n)
        } else {
            None
        }
    }
}
enum Slot<'a> {
    Pending,
    Desc(Rc<Class<'a>>),
    Text(String),
    Object(Object<'a>),
    Bytes(&'a [u8]),
}
struct Parser<'a> {
    input: &'a [u8],
    slots: Vec<Slot<'a>>,
    remaining: usize,
    records: Vec<usize>,
}
impl<'a> Parser<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (data, rest) = self
            .input
            .split_at_checked(n)
            .context("旧版 Charles 数据不完整")?;
        self.input = rest;
        Ok(data)
    }
    fn fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into()?)
    }
    fn tag(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn count(&mut self) -> Result<usize> {
        Ok(u32::from_be_bytes(self.fixed()?) as usize)
    }
    fn name(&mut self) -> Result<&'a str> {
        let n = u16::from_be_bytes(self.fixed()?) as usize;
        ensure!(n <= 4096, "Java 字段名过长");
        Ok(std::str::from_utf8(self.take(n)?)?)
    }
    fn reserve(&mut self) -> Result<usize> {
        let id = self.slots.len();
        ensure!(id < 500_000, "旧版 Charles 对象过多");
        self.slots.push(Slot::Pending);
        Ok(id)
    }
    fn reference(&mut self) -> Result<usize> {
        let id = self.count()?.checked_sub(0x7e0000).context("无效引用")?;
        ensure!(id < self.slots.len(), "Java 引用越界");
        Ok(id)
    }
    fn cost(&mut self, n: usize) -> Result<()> {
        self.remaining = self.remaining.checked_sub(n).context("旧版会话过于复杂")?;
        Ok(())
    }
    fn desc(&mut self, depth: usize) -> Result<Option<Rc<Class<'a>>>> {
        ensure!(depth < 72, "类层级过深");
        match self.tag()? {
            0x70 => Ok(None),
            0x71 => {
                let id = self.reference()?;
                let Slot::Desc(desc) = &self.slots[id] else {
                    bail!("无效类引用")
                };
                Ok(Some(desc.clone()))
            }
            0x72 => {
                let id = self.reserve()?;
                let name = self.name()?;
                self.take(8)?;
                let flags = self.tag()?;
                let n = u16::from_be_bytes(self.fixed()?) as usize;
                ensure!(n <= 1024, "Java 类字段过多");
                self.cost(n + 1)?;
                let mut fields = Vec::new();
                for _ in 0..n {
                    let tag = self.tag()?;
                    let key = self.name()?;
                    if matches!(tag, b'L' | b'[') {
                        self.value(depth + 1)?;
                    }
                    fields.push((tag, key));
                }
                self.extra(depth + 1, &mut Object::default())?;
                let parent = self.desc(depth + 1)?;
                let height = parent.as_ref().map_or(1, |v| v.height + 1);
                ensure!(height <= 64, "类层级过深");
                let class = Rc::new(Class {
                    name,
                    flags,
                    fields,
                    parent,
                    height,
                });
                self.slots[id] = Slot::Desc(class.clone());
                Ok(Some(class))
            }
            _ => bail!("不支持的旧版类描述"),
        }
    }
    fn extra(&mut self, depth: usize, object: &mut Object<'a>) -> Result<()> {
        while self.input.first() != Some(&0x78) {
            object.extra.push(self.value(depth)?);
        }
        self.take(1)?;
        Ok(())
    }
    fn fields(&mut self, c: &Class<'a>, o: &mut Object<'a>, depth: usize) -> Result<()> {
        let mut chain = vec![c];
        while let Some(parent) = chain.last().and_then(|c| c.parent.as_deref()) {
            ensure!(chain.len() < 64, "Java 继承过深");
            chain.push(parent);
        }
        for c in chain.into_iter().rev() {
            self.cost(c.fields.len() + 1)?;
            for &(t, key) in &c.fields {
                let value = match t {
                    b'L' | b'[' => self.value(depth)?,
                    b'B' | b'Z' => Value::Int(self.tag()? as i64),
                    b'S' | b'C' => Value::Int(i16::from_be_bytes(self.fixed()?) as i64),
                    b'I' | b'F' => Value::Int(i32::from_be_bytes(self.fixed()?) as i64),
                    b'J' | b'D' => Value::Int(i64::from_be_bytes(self.fixed()?)),
                    _ => bail!("旧版会话字段类型无效"),
                };
                o.fields.push((key, value));
            }
            ensure!(c.flags & 4 == 0 || c.flags & 8 != 0, "不支持此序列化版本");
            if c.flags & 9 != 0 {
                self.extra(depth, o)?;
            }
        }
        Ok(())
    }
    fn value(&mut self, depth: usize) -> Result<Value<'a>> {
        ensure!(depth < 72, "旧版会话引用过深");
        self.cost(1)?;
        let tag = self.tag()?;
        let id = match tag {
            0x70 => return Ok(Value::Null),
            0x71 => self.reference()?,
            0x74 | 0x7c => {
                let n = if tag == 0x74 {
                    u16::from_be_bytes(self.fixed()?) as usize
                } else {
                    usize::try_from(u64::from_be_bytes(self.fixed()?))?
                };
                ensure!(n <= 4 * 1024 * 1024, "Java 字符串过长");
                let id = self.reserve()?;
                self.slots[id] = Slot::Text(modified_utf(self.take(n)?)?);
                id
            }
            0x73 | 0x75 | 0x76 | 0x7e => {
                let c = self.desc(depth + 1)?.context("Java 类缺失")?;
                let id = self.reserve()?;
                let mut object = Object::default();
                let slot = match tag {
                    0x73 => {
                        self.fields(&c, &mut object, depth + 1)?;
                        if c.name == "com.xk72.charles.model.Transaction" {
                            ensure!(self.records.len() < MAX_SESSIONS, "会话数量过多");
                            self.records.push(id);
                        }
                        Slot::Object(object)
                    }
                    0x75 => {
                        let n = self.count()?;
                        match c.name {
                            "[B" | "[Z" => Slot::Bytes(self.take(n)?),
                            "[S" | "[C" => Slot::Bytes(self.take(n * 2)?),
                            "[I" | "[F" => Slot::Bytes(self.take(n * 4)?),
                            "[J" | "[D" => Slot::Bytes(self.take(n * 8)?),
                            _ => {
                                ensure!(n <= self.remaining, "对象数组过长");
                                for _ in 0..n {
                                    object.extra.push(self.value(depth + 1)?);
                                }
                                Slot::Object(object)
                            }
                        }
                    }
                    0x7e => {
                        self.value(depth + 1)?;
                        Slot::Object(object)
                    }
                    _ => Slot::Object(object),
                };
                self.slots[id] = slot;
                id
            }
            0x77 | 0x7a => {
                let n = if tag == 0x77 {
                    self.tag()? as usize
                } else {
                    self.count()?
                };
                return Ok(Value::Block(self.take(n)?));
            }
            _ => bail!("无法读取该版本的 .chls 文件，建议用 Charles 另存为 .chlz"),
        };
        Ok(Value::Ref(id))
    }
    fn slot(&self, v: Value<'a>) -> Option<&Slot<'a>> {
        if let Value::Ref(id) = v {
            self.slots.get(id)
        } else {
            None
        }
    }
    fn obj(&self, v: Value<'a>) -> Option<&Object<'a>> {
        if let Some(Slot::Object(o)) = self.slot(v) {
            Some(o)
        } else {
            None
        }
    }
    fn string(&self, v: Value<'a>) -> Option<&str> {
        if let Some(Slot::Text(s)) = self.slot(v) {
            Some(s)
        } else {
            None
        }
    }
    fn part(&self, t: &Object<'a>, prefix: &str) -> Result<Part> {
        let body = t.get(&format!("{prefix}Body"));
        let mut part = Part::default();
        if let Some(Slot::Bytes(b)) = self.slot(body) {
            part.bytes = b[..b.len().min(crate::store::DISPLAY_CAP)].to_vec();
            part.truncated = part.bytes.len() != b.len();
        }
        part.sizes.body = t
            .num(&format!("{prefix}SizeLong"))
            .filter(|&n| n > 0)
            .or_else(|| t.num(&format!("{prefix}Size")).filter(|&n| n > 0));
        if let Some(header) = self.obj(t.get(&format!("{prefix}Header"))) {
            let mut fields = Vec::new();
            let list = |name: &str| {
                self.obj(header.get(name))
                    .map(|o| {
                        o.extra
                            .iter()
                            .filter(|v| !matches!(v, Value::Block(_)))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            };
            let keys = list("fieldNames");
            let values = list("fieldValues");
            ensure!(
                keys.len() == values.len() && keys.len() <= 4096,
                "旧版消息头数量无效"
            );
            let mut len = 0;
            for (k, v) in keys.iter().zip(values) {
                let name = self.string(**k).context("旧版消息头名称无效")?;
                let value = self.string(*v).context("旧版消息头值无效")?;
                len += name.len() + value.len();
                ensure!(len <= 131072, "旧版消息头过大");
                fields.push(Field {
                    name: name.into(),
                    value: value.into(),
                });
            }
            let line = header
                .extra
                .iter()
                .rev()
                .find_map(|v| self.string(*v))
                .or_else(|| self.string(header.get("firstLine")));
            part.status = line
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
                .or_else(|| {
                    fields
                        .iter()
                        .find(|f| f.name == ":status")?
                        .value
                        .parse()
                        .ok()
                });
            part.header = Some(Head {
                headers: fields,
                first_line: line.map(str::to_owned),
            });
        }
        Ok(part)
    }
    fn record(&self, t: &Object<'a>) -> Result<Record> {
        let date = |key: &str| -> Option<String> {
            let bytes = self.obj(t.get(key))?.extra.iter().find_map(|v| {
                if let Value::Block(b) = v {
                    Some(*b)
                } else {
                    None
                }
            })?;
            let ms = i64::from_be_bytes(bytes.try_into().ok()?);
            timestamp(time::OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000).ok()?)
                .ok()
        };
        let text = |key: &str| self.string(t.get(key)).unwrap_or_default().to_owned();
        Ok(Record {
            method: text("scheme"),
            scheme: text("protocol"),
            protocol_version: text("protocolVersion"),
            host: text("host"),
            port: t.num("port").unwrap_or_default() as i32,
            path: Some(text("file")),
            notes: Some(text("notes")),
            times: Times {
                start: date("startTime").context("旧版事务缺少时间")?,
                request_begin: date("requestBeginTime"),
                request_complete: date("requestCompleteTime"),
                response_begin: date("responseBeginTime"),
                end: date("endTime"),
            },
            request: self.part(t, "request")?,
            response: Some(self.part(t, "response")?),
            ..Default::default()
        })
    }
}
fn modified_utf(bytes: &[u8]) -> Result<String> {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return Ok(s.to_owned());
    }
    let mut units = Vec::new();
    let mut it = bytes.iter().copied();
    while let Some(first) = it.next() {
        let (mut v, n) = match first {
            0..=127 => (first as u16, 0),
            0xc0..=0xdf => ((first & 31) as u16, 1),
            0xe0..=0xef => ((first & 15) as u16, 2),
            _ => bail!("Java 字符串编码无效"),
        };
        for _ in 0..n {
            let next = it
                .next()
                .filter(|b| b & 0xc0 == 0x80)
                .context("Java 字符串编码无效")?;
            v = v << 6 | u16::from(next & 63);
        }
        units.push(v);
    }
    Ok(String::from_utf16(&units)?)
}
pub(super) fn read(data: &[u8], add: &mut Add<'_>) -> Result<()> {
    let input = data
        .strip_prefix(&[0xac, 0xed, 0, 5])
        .context("旧版 .chls 文件头无效")?;
    let mut p = Parser {
        input,
        remaining: 1_500_000,
        slots: Vec::new(),
        records: Vec::new(),
    };
    p.value(0)?;
    ensure!(p.input.is_empty(), "旧版文件包含额外数据");
    let mut records = std::mem::take(&mut p.records);
    records.sort_by_key(|&i| {
        let obj = p.obj(Value::Ref(i))?;
        let v = p.obj(obj.get("startTime"))?.extra.first()?;
        if let Value::Block(b) = v {
            Some(i64::from_be_bytes((*b).try_into().ok()?))
        } else {
            None
        }
    });
    for id in records {
        add(p.record(p.obj(Value::Ref(id)).context("事务读取失败")?)?)?;
    }
    Ok(())
}
