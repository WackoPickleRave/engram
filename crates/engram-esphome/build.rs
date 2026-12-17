use std::env;
use std::fs;
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let proto_dir = manifest_dir.join("proto");
    let api_proto = proto_dir.join("api.proto");
    let options_proto = proto_dir.join("api_options.proto");

    println!("cargo:rerun-if-changed={}", api_proto.display());
    println!("cargo:rerun-if-changed={}", options_proto.display());

    let mut config = prost_build::Config::new();
    config.compile_protos(&[&api_proto], &[&proto_dir])?;

    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    let proto_text = fs::read_to_string(&api_proto)?;
    let generated = generate_wire_table(&proto_text);
    fs::write(out_dir.join("wire_ids.rs"), generated)?;

    Ok(())
}

struct MessageMeta {
    name: String,
    id: u32,
    has_key: bool,
    has_name: bool,
    has_bool_state: bool,
}

fn generate_wire_table(proto_text: &str) -> String {
    let mut messages: Vec<MessageMeta> = Vec::new();
    let lines: Vec<&str> = proto_text.lines().collect();
    let mut i = 0usize;
    let mut brace_depth = 0i32;

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if brace_depth == 0 && trimmed.starts_with("message ") && trimmed.ends_with('{') {
            let name = trimmed
                .trim_start_matches("message ")
                .trim_end_matches('{')
                .trim()
                .to_string();

            let mut msg_depth = 1i32;
            let mut id: Option<u32> = None;
            let mut has_key = false;
            let mut has_name = false;
            let mut has_bool_state = false;
            i += 1;

            while i < lines.len() && msg_depth > 0 {
                let line = lines[i].trim();
                let opens = line.matches('{').count() as i32;
                let closes = line.matches('}').count() as i32;

                if msg_depth == 1 {
                    if let Some(rest) = line.strip_prefix("option (id) = ") {
                        if let Some(num_str) = rest.split(';').next() {
                            if let Ok(parsed) = num_str.trim().parse::<u32>() {
                                id = Some(parsed);
                            }
                        }
                    } else if line.starts_with("fixed32 key = ") {
                        has_key = true;
                    } else if line.starts_with("string name = ") {
                        has_name = true;
                    } else if line.starts_with("bool state = ") {
                        has_bool_state = true;
                    }
                }

                msg_depth += opens - closes;
                i += 1;
            }

            if let Some(msg_id) = id {
                messages.push(MessageMeta {
                    name,
                    id: msg_id,
                    has_key,
                    has_name,
                    has_bool_state,
                });
            }
            continue;
        }

        brace_depth += trimmed.matches('{').count() as i32;
        brace_depth -= trimmed.matches('}').count() as i32;
        i += 1;
    }

    let mut out = String::new();
    out.push_str("// Auto-generated from proto/api.proto by build.rs\n\n");
    out.push_str("pub trait EspHomeMessage: prost::Message + Default {\n");
    out.push_str("    const MSG_ID: u32;\n");
    out.push_str("}\n\n");

    for msg in &messages {
        let const_name = to_screaming_snake(&msg.name);
        out.push_str(&format!("pub const MSG_{const_name}: u32 = {};\n", msg.id));
    }
    out.push('\n');

    for msg in &messages {
        let rust_name = to_prost_camel(&msg.name);
        out.push_str(&format!(
            "impl EspHomeMessage for proto::{rust_name} {{\n    const MSG_ID: u32 = {};\n}}\n",
            msg.id
        ));
    }

    out.push_str("\n#[derive(Debug, Clone, PartialEq, Eq)]\n");
    out.push_str("pub struct EntityInfo {\n    pub key: u32,\n    pub name: String,\n}\n\n");

    out.push_str("pub fn decode_entity_info(msg_type: u32, payload: &[u8]) -> Option<EntityInfo> {\n");
    out.push_str("    use prost::Message;\n");
    out.push_str("    match msg_type {\n");
    for msg in &messages {
        if msg.name.starts_with("ListEntities")
            && msg.name.ends_with("Response")
            && msg.has_key
            && msg.has_name
        {
            let rust_name = to_prost_camel(&msg.name);
            out.push_str(&format!(
                "        {} => proto::{rust_name}::decode(payload).ok().map(|m| EntityInfo {{ key: m.key, name: m.name }}),\n",
                msg.id
            ));
        }
    }
    out.push_str("        _ => None,\n    }\n}\n\n");

    out.push_str("#[derive(Debug, Clone, PartialEq, Eq)]\n");
    out.push_str("pub struct EntityStateUpdate {\n    pub key: u32,\n    pub bool_state: Option<bool>,\n}\n\n");

    out.push_str("pub fn decode_entity_state(msg_type: u32, payload: &[u8]) -> Option<EntityStateUpdate> {\n");
    out.push_str("    use prost::Message;\n");
    out.push_str("    match msg_type {\n");
    for msg in &messages {
        let is_state_msg = (msg.name.ends_with("StateResponse") || msg.name == "EventResponse")
            && !msg.name.starts_with("ListEntities");
        if is_state_msg && msg.has_key {
            let rust_name = to_prost_camel(&msg.name);
            let state_expr = if msg.has_bool_state {
                "Some(m.state)"
            } else {
                "None"
            };
            out.push_str(&format!(
                "        {} => proto::{rust_name}::decode(payload).ok().map(|m| EntityStateUpdate {{ key: m.key, bool_state: {} }}),\n",
                msg.id, state_expr
            ));
        }
    }
    out.push_str("        _ => None,\n    }\n}\n");

    out
}

fn to_prost_camel(name: &str) -> String {
    let snake = to_screaming_snake(name).to_ascii_lowercase();
    let mut out = String::with_capacity(name.len());
    for part in snake.split('_').filter(|s| !s.is_empty()) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.push(first.to_ascii_uppercase());
            out.extend(chars);
        }
    }
    out
}

fn to_screaming_snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 8);
    let chars: Vec<char> = name.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if ch.is_uppercase() {
            if idx > 0 {
                let prev = chars[idx - 1];
                let next_lower = chars.get(idx + 1).is_some_and(|c| c.is_lowercase());
                if prev.is_lowercase() || (prev.is_uppercase() && next_lower) {
                    out.push('_');
                }
            }
            out.push(ch);
        } else {
            out.push(ch.to_ascii_uppercase());
        }
    }
    out
}
