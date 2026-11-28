// Condemned2 port: dump a SWF's AVM1 code (DoAction / DoInitAction / clip actions / functions)
// with constant-pool strings resolved.  usage: avm1dump <movie.swf> [filter]
use swf::avm1::read::Reader;
use swf::avm1::types::{Action, Value};
use swf::{Tag, read};

fn dump(code: &[u8], ver: u8, depth: usize, pool: &mut Vec<String>) {
    let mut r = Reader::new(code, ver);
    let pad = "  ".repeat(depth);
    loop {
        if r.get_mut().is_empty() { return; }
        let a = match r.read_action() {
            Ok(a) => a,
            Err(e) => { println!("{pad}<err {e:?}>"); return; }
        };
        match &a {
            Action::End => return,
            Action::ConstantPool(p) => {
                *pool = p.strings.iter().map(|s| s.to_string_lossy(swf::UTF_8)).collect();
                println!("{pad}ConstantPool[{}]", pool.len());
            }
            Action::Push(p) => {
                let v: Vec<String> = p.values.iter().map(|v| match v {
                    Value::ConstantPool(i) => format!("'{}'", pool.get(*i as usize).cloned().unwrap_or_default()),
                    Value::Str(s) => format!("\"{}\"", s.to_string_lossy(swf::UTF_8)),
                    other => format!("{other:?}"),
                }).collect();
                println!("{pad}Push {}", v.join(", "));
            }
            Action::DefineFunction(f) => {
                println!("{pad}function {}({:?}) {{", f.name.to_string_lossy(swf::UTF_8),
                    f.params.iter().map(|p| p.to_string_lossy(swf::UTF_8)).collect::<Vec<_>>());
                dump(f.actions, ver, depth + 1, &mut pool.clone());
                println!("{pad}}}");
            }
            Action::DefineFunction2(f) => {
                println!("{pad}function2 {}({:?}) {{", f.name.to_string_lossy(swf::UTF_8),
                    f.params.iter().map(|p| (p.register_index, p.name.to_string_lossy(swf::UTF_8))).collect::<Vec<_>>());
                dump(f.actions, ver, depth + 1, &mut pool.clone());
                println!("{pad}}}");
            }
            other => println!("{pad}{other:?}"),
        }
    }
}

fn tags(t: &[Tag], ver: u8, where_: &str) {
    let mut frame = 1;
    for tag in t {
        match tag {
            Tag::ShowFrame => frame += 1,
            Tag::DoAction(code) => { println!("== DoAction {where_} frame {frame}"); dump(code, ver, 1, &mut vec![]); }
            Tag::DoInitAction { id, action_data } => { println!("== DoInitAction sprite {id}"); dump(action_data, ver, 1, &mut vec![]); }
            Tag::DefineSprite(s) => tags(&s.tags, ver, &format!("sprite {}", s.id)),
            Tag::PlaceObject(p) => if let Some(ca) = &p.clip_actions {
                for c in &ca.records { println!("== ClipAction {where_} depth {} {:?}", p.depth, c.events); dump(c.action_data, ver, 1, &mut vec![]); }
            },
            Tag::ExportAssets(e) => for a in e.iter() { println!("== Export {} = {}", a.id, a.name.to_string_lossy(swf::UTF_8)); },
            Tag::ImportAssets { url, imports } => for a in imports.iter() { println!("== Import {} = {} from {}", a.id, a.name.to_string_lossy(swf::UTF_8), url.to_string_lossy(swf::UTF_8)); },
            _ => {}
        }
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let data = std::fs::read(&a[1]).expect("read");
    let buf = read::decompress_swf(&data[..]).expect("swf");
    let swf = read::parse_swf(&buf).expect("parse");
    tags(&swf.tags, swf.header.version(), "root");
}
