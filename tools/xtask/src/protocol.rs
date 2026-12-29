use super::*;
use prost::Message;
use prost_types::{
    DescriptorProto, EnumDescriptorProto, FileDescriptorSet, field_descriptor_proto::Label,
};

#[derive(Default)]
struct Signatures {
    declarations: BTreeMap<String, String>,
    required_fields: Vec<(String, String)>,
}

fn signatures(set: &FileDescriptorSet) -> Signatures {
    fn enumeration(prefix: &str, value: &EnumDescriptorProto, out: &mut Signatures) {
        let name = format!("{prefix}.{}", value.name.as_deref().unwrap_or(""));
        for entry in &value.value {
            out.declarations.insert(
                format!("{name}.{}", entry.number.unwrap_or(0)),
                entry.name.clone().unwrap_or_default(),
            );
        }
    }
    fn message(prefix: &str, value: &DescriptorProto, out: &mut Signatures) {
        let name = format!("{prefix}.{}", value.name.as_deref().unwrap_or(""));
        out.declarations.insert(name.clone(), "message".into());
        for field in &value.field {
            let key = format!("{name}.{}", field.number());
            if field.label() == Label::Required {
                out.required_fields.push((name.clone(), key.clone()));
            }
            out.declarations.insert(
                key,
                format!(
                    "{:?}",
                    (
                        &field.name,
                        &field.r#type,
                        &field.type_name,
                        &field.label,
                        &field.default_value,
                        &field.oneof_index
                    )
                ),
            );
        }
        for nested in &value.nested_type {
            message(&name, nested, out);
        }
        for value in &value.enum_type {
            enumeration(&name, value, out);
        }
    }
    let mut out = Signatures::default();
    for file in &set.file {
        let package = file.package.as_deref().unwrap_or("");
        for value in &file.message_type {
            message(package, value, &mut out);
        }
        for value in &file.enum_type {
            enumeration(package, value, &mut out);
        }
    }
    out
}
pub fn check(root: &Path, candidate: &Path) -> Result<()> {
    let src = candidate.join("src");
    let temporary = root.join("target/proto-probe");
    fs::create_dir_all(&temporary)?;
    let descriptor = temporary.join("candidate.bin");
    let compiler = protoc_bin_vendored::protoc_bin_path()?;
    let mut command = Command::new(compiler);
    command
        .arg(format!("--proto_path={}", src.display()))
        .arg(format!("--descriptor_set_out={}", descriptor.display()))
        .arg("--include_imports");
    for name in mozc::PROTOS {
        command.arg(src.join(format!("protocol/{name}.proto")));
    }
    run(&mut command)?;
    compare(root, &descriptor)
}

pub fn compare(root: &Path, descriptor: &Path) -> Result<()> {
    let old = FileDescriptorSet::decode(
        fs::read(root.join(mozc::GENERATED).join("mozc-descriptor.bin"))?.as_slice(),
    )?;
    let new = FileDescriptorSet::decode(fs::read(descriptor)?.as_slice())?;
    let previous = signatures(&old).declarations;
    let current = signatures(&new);
    let mut changed = Vec::new();
    for (name, value) in &previous {
        if current.declarations.get(name) != Some(value) {
            changed.push(name.clone());
        }
    }
    // 旧版が送る既存のメッセージには、新たに必須となったフィールドがない。
    for (message, field) in current.required_fields {
        if previous.contains_key(&message) && !previous.contains_key(&field) {
            changed.push(format!("{field} (new required field)"));
        }
    }
    ensure!(
        changed.is_empty(),
        "incompatible protocol fields or enums: {}",
        changed.join(", ")
    );
    println!("existing protocol fields and enum values are compatible");
    Ok(())
}
