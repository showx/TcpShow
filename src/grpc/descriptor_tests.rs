use super::*;
use prost_reflect::prost::Message;
use prost_reflect::prost_types::{
    field_descriptor_proto::Type, DescriptorProto, FieldDescriptorProto, FileDescriptorProto,
    FileDescriptorSet, MethodDescriptorProto, ServiceDescriptorProto,
};

fn file() -> Vec<u8> {
    let message = |name: &str, key: &str, ty: Type| DescriptorProto {
        name: Some(name.into()),
        field: vec![FieldDescriptorProto {
            name: Some(key.into()),
            number: Some(1),
            r#type: Some(ty as i32),
            ..Default::default()
        }],
        ..Default::default()
    };
    FileDescriptorSet {
        file: vec![FileDescriptorProto {
            syntax: Some("proto3".into()),
            name: Some("catalog.proto".into()),
            package: Some("demo".into()),
            message_type: vec![
                message("Query", "id", Type::Sint32),
                message("Item", "name", Type::String),
            ],
            service: vec![ServiceDescriptorProto {
                name: Some("Catalog".into()),
                method: vec![MethodDescriptorProto {
                    name: Some("Read".into()),
                    input_type: Some(".demo.Query".into()),
                    output_type: Some(".demo.Item".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
    .encode_to_vec()
}

#[test]
fn imports_binary_set_and_selects_method_and_direction_by_path() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("demo.protoset");
    std::fs::write(&path, file())?;
    let ctx = egui::Context::default();
    let mut state = Current::get(&ctx);
    assert!(!state.active());
    state.replace(&ctx, Some(Loaded::load(&path)?));
    let shared = Current::get(&ctx);
    let request = shared.resolve("/demo.Catalog/Read?query=x", false).unwrap();
    let response = shared.resolve("/v2/demo.Catalog/Read", true).unwrap();
    assert_eq!(request.full_name(), "demo.Query");
    assert_eq!(response.full_name(), "demo.Item");
    assert!(shared.resolve("/demo.Catalog/read", false).is_none());
    assert!(shared.resolve("/demo.Other/Read", true).is_none());
    let req = render(request, &[8, 83]).unwrap();
    assert_eq!(req.text.trim(), "id: -42");
    let res = render(response.clone(), b"\x0a\x05alpha").unwrap();
    assert_eq!(res.text.trim(), "name: \"alpha\"");
    let old = render(response.clone(), &[16, 7]).unwrap();
    assert!(old.warning.is_some() && old.text.contains("#2"));
    assert!(render(response.clone(), &[10, 255]).is_err());
    assert!(render(response, &vec![0; 256 * 1024 + 1]).is_err());
    state.replace(&ctx, None);
    assert!(!Current::get(&ctx).active());
    assert!(Current::get(&ctx).revision > shared.revision);
    Ok(())
}

#[test]
fn rejects_raw_source_invalid_empty_or_oversized_sets() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("bad.pb");
    for bad in [&b"syntax = \"proto3\";"[..], &[0xff, 0xff], &[], &[10, 0]] {
        std::fs::write(&path, bad)?;
        assert!(Loaded::load(&path).is_err());
    }
    File::create(&path)?.set_len(FILE_LIMIT + 1)?;
    assert!(Loaded::load(&path).is_err());
    Ok(())
}

#[test]
fn descriptor_set_resolves_public_imports_without_following_cycles() -> Result<()> {
    let mut set = FileDescriptorSet::decode(file().as_slice())?;
    let messages = std::mem::take(&mut set.file[0].message_type);
    set.file[0].dependency = vec!["reexport.proto".into()];
    set.file.push(FileDescriptorProto {
        name: Some("reexport.proto".into()),
        dependency: vec!["models.proto".into()],
        public_dependency: vec![0],
        ..Default::default()
    });
    // Missing dependencies must not silently hide a service method.
    assert!(parse_set(&set.encode_to_vec()).is_err());
    set.file.push(FileDescriptorProto {
        name: Some("models.proto".into()),
        package: Some("demo".into()),
        message_type: messages,
        ..Default::default()
    });
    assert_eq!(parse_set(&set.encode_to_vec())?.services().len(), 1);
    set.file[2].dependency = vec!["reexport.proto".into()];
    set.file[2].public_dependency = vec![0];
    assert!(parse_set(&set.encode_to_vec()).is_err());
    Ok(())
}

const SERVICE: &str = r#"
    syntax = "proto3";
    package sample;
    import "models.proto";
    import "google/protobuf/empty.proto";
    service Catalog {
        rpc Read(Query) returns (stream Item);
        rpc Clear(google.protobuf.Empty) returns (google.protobuf.Empty);
    }
"#;

const MODELS: &str = r#"
    syntax = "proto3";
    package sample;
    import "google/protobuf/timestamp.proto";
    message Query { sint32 query_id = 1; }
    message Item {
        string title = 1;
        google.protobuf.Timestamp updated_at = 2;
        map<string, string> tags = 3;
    }
"#;

#[test]
fn direct_source_resolves_model_imports_and_well_known_types() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = dir.path().join("catalog.proto");
    std::fs::write(&service, SERVICE)?;
    std::fs::write(dir.path().join("models.proto"), MODELS)?;
    let loaded = Loaded::load(&service)?;
    let item = loaded.resolve("/sample.Catalog/Read?key=1", true).unwrap();
    let request = loaded.resolve("/sample.Catalog/Read", false).unwrap();
    assert_eq!(
        render(request, &[8, 83]).unwrap().text.trim(),
        "query_id: -42"
    );
    let text = render(item, b"\x0a\x05alpha\x12\x02\x08\x06").unwrap().text;
    assert!(text.contains("title: \"alpha\"") && text.contains("seconds: 6"));
    assert_eq!(
        loaded
            .resolve("/sample.Catalog/Clear", false)
            .unwrap()
            .full_name(),
        "google.protobuf.Empty"
    );

    let ctx = egui::Context::default();
    let mut current = Current::get(&ctx);
    current.replace(&ctx, Some(loaded));
    let names = current.message_names();
    assert!(names.iter().any(|n| n == "sample.Item"));
    assert!(!names.iter().any(|n| n.ends_with("TagsEntry")));
    assert!(current.message(".sample.Item").is_some());
    assert!(current.message("sample.Item.TagsEntry").is_none());
    Ok(())
}

#[test]
fn project_root_multi_file_import_and_reload_keep_last_working_set() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::create_dir(dir.path().join("rpc"))?;
    std::fs::create_dir(dir.path().join("model"))?;
    let path = dir.path().join("rpc/catalog.proto");
    let models = dir.path().join("model/types.proto");
    let reexport = dir.path().join("model/all.proto");
    std::fs::write(&path, SERVICE.replace("models.proto", "model/all.proto"))?;
    std::fs::write(&models, MODELS)?;
    std::fs::write(
        &reexport,
        r#"syntax = "proto3"; import public "model/types.proto";"#,
    )?;
    // The normal importer must not guess a root by walking up directories.
    assert!(Loaded::load(&path).is_err());
    let selection =
        sources::Selection::new(vec![path, models.clone()], Some(dir.path().to_owned()))?;
    let loaded = Loaded::compile(selection)?;
    assert_eq!(loaded.pool.services().len(), 1);
    std::fs::write(&models, "syntax = \"proto3\"; message Invalid {")?;
    let Err(err) = loaded.reload() else {
        panic!("invalid definition must not load")
    };
    assert!(format!("{err:#}").contains("types.proto"));
    let render_item = |s: &Loaded| {
        let msg = s.resolve("/sample.Catalog/Read", true).unwrap();
        render(msg, b"\x0a\x03foo").unwrap().text
    };
    assert_eq!(render_item(&loaded).trim(), "title: \"foo\"");
    std::fs::write(&models, MODELS.replace("string title", "string label"))?;
    assert_eq!(render_item(&loaded.reload()?).trim(), "label: \"foo\"");
    Ok(())
}

#[test]
fn plain_proto2_messages_and_binary_sets_work_without_services() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let proto = dir.path().join("messages.proto");
    std::fs::write(
        &proto,
        "\u{feff}syntax = \"proto2\"; package test; message Local { required string title = 1; }",
    )?;
    let source = Loaded::load(&proto)?;
    assert_eq!(source.methods, 0);
    assert_eq!(source.names, ["test.Local"]);
    let mut set = FileDescriptorSet::decode(file().as_slice())?;
    set.file[0].service.clear();
    let path = dir.path().join("plain.pb");
    std::fs::write(&path, set.encode_to_vec())?;
    let binary = Loaded::load(&path)?;
    assert_eq!(binary.names, ["demo.Item", "demo.Query"]);
    Ok(())
}

#[test]
fn rejects_out_of_scope_dependencies_cycles_and_large_source_graphs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("rpc");
    std::fs::create_dir(&root)?;
    let path = root.join("catalog.proto");
    let external = dir.path().join("external.proto");
    std::fs::write(&external, MODELS)?;
    let import = |name: &str| -> Result<()> {
        std::fs::write(&path, SERVICE.replace("models.proto", name))?;
        assert!(Loaded::load(&path).is_err(), "{name}");
        Ok(())
    };
    for name in [
        "../external.proto",
        "missing.proto",
        "catalog.proto",
        "models.pb",
        external.to_str().unwrap(),
    ] {
        import(name)?;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&external, root.join("alias.proto"))?;
        std::os::unix::fs::symlink(dir.path(), root.join("jump"))?;
        import("alias.proto")?;
        import("jump/external.proto")?;
        assert!(Loaded::load(&root.join("alias.proto")).is_err());
    }
    let model = root.join("models.proto");
    std::fs::write(&model, r#"syntax = "proto3"; import "catalog.proto";"#)?;
    import("models.proto")?;
    File::create(&model)?.set_len(FILE_LIMIT)?;
    let Err(err) = Loaded::load(&path) else {
        panic!("combined budget not enforced")
    };
    assert!(format!("{err:#}").contains("4 MiB"));
    Ok(())
}
