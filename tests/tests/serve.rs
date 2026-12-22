use std::{
    collections::HashMap,
    fs, thread,
    time::{Duration, Instant},
};

use insta::{assert_snapshot, assert_yaml_snapshot, with_settings};
use rbx_dom_weak::{
    types::{Ref, Variant},
    ustr, UstrMap,
};
use reqwest::StatusCode;
use tempfile::tempdir;

use crate::rojo_test::{
    internable::InternAndRedact,
    serve_util::{deserialize_msgpack, run_serve_test, serialize_to_xml_model, TestServeSession},
};

use librojo::web_api::{
    InstanceUpdate, SerializeResponse, SocketPacketBody, SocketPacketType, WriteRequest,
};

#[test]
fn rejects_dns_rebinding_requests() {
    run_serve_test("empty", |session, _redactions| {
        let port = session.port();
        let local_host = format!("localhost:{port}");

        // A request carrying a local Host header is served normally.
        assert_eq!(
            session
                .api_rojo_response_with_headers(&[("host", &local_host)])
                .status(),
            reqwest::StatusCode::OK,
        );

        // A request whose Host is a foreign hostname, as a DNS-rebound page
        // would send, is rejected with a generic 404 that reveals nothing about
        // the server.
        assert_rejected(session.api_rojo_response_with_headers(&[("host", "evil.com")]));

        // Even with a local Host, a present-but-foreign Origin is rejected.
        let foreign_origin = format!("http://evil.com:{port}");
        assert_rejected(
            session.api_rojo_response_with_headers(&[
                ("host", &local_host),
                ("origin", &foreign_origin),
            ]),
        );
    });
}

/// Asserts that a Host/Origin rejection is a generic 404 whose body and
/// content-type do not identify the server as Rojo.
fn assert_rejected(response: reqwest::blocking::Response) {
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(
        !content_type.contains("msgpack"),
        "rejection should not use the msgpack API content-type, got {content_type:?}",
    );

    let body = response.text().expect("Failed to read response body");
    let body_lower = body.to_lowercase();
    assert!(
        !body_lower.contains("rojo") && !body_lower.contains("rebinding"),
        "rejection body should not identify the server, got {body:?}",
    );
}

#[test]
fn allows_api_open_from_loopback_peer() {
    run_serve_test("empty", |session, _redactions| {
        // The harness always connects over loopback, so the local-only gate on
        // /api/open must let the request through. A bogus instance id then fails
        // id parsing with 400, which confirms we got past the gate rather than
        // being rejected with 403.
        assert_eq!(
            session.api_open_status("not-a-real-ref"),
            reqwest::StatusCode::BAD_REQUEST,
        );
    });
}

#[test]
fn empty() {
    run_serve_test("empty", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("empty_info", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "empty_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn scripts() {
    run_serve_test("scripts", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("scripts_info", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        with_settings!({ sort_maps => true }, {
            assert_yaml_snapshot!(
                "scripts_all",
                read_response.intern_and_redact(&mut redactions, root_id)
            );
        });

        fs::write(session.path().join("src/foo.lua"), "Updated foo!").unwrap();

        let socket_packet = session
            .get_api_socket_packet(SocketPacketType::Messages, 0)
            .unwrap();
        assert_yaml_snapshot!(
            "scripts_subscribe",
            socket_packet.intern_and_redact(&mut redactions, ())
        );

        let read_response = session.get_api_read(root_id).unwrap();
        with_settings!({ sort_maps => true }, {
            assert_yaml_snapshot!(
                "scripts_all-2",
                read_response.intern_and_redact(&mut redactions, root_id)
            );
        });
    });
}

#[test]
fn add_folder() {
    run_serve_test("add_folder", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("add_folder_info", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "add_folder_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );

        fs::create_dir(session.path().join("src/my-new-folder")).unwrap();

        let socket_packet = session
            .get_api_socket_packet(SocketPacketType::Messages, 0)
            .unwrap();
        assert_yaml_snapshot!(
            "add_folder_subscribe",
            socket_packet.intern_and_redact(&mut redactions, ())
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "add_folder_all-2",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn remove_file() {
    run_serve_test("remove_file", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("remove_file_info", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "remove_file_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );

        fs::remove_file(session.path().join("src/hello.txt")).unwrap();

        let socket_packet = session
            .get_api_socket_packet(SocketPacketType::Messages, 0)
            .unwrap();
        assert_yaml_snapshot!(
            "remove_file_subscribe",
            socket_packet.intern_and_redact(&mut redactions, ())
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "remove_file_all-2",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn edit_init() {
    run_serve_test("edit_init", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("edit_init_info", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "edit_init_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );

        fs::write(session.path().join("src/init.lua"), b"-- Edited contents").unwrap();

        let socket_packet = session
            .get_api_socket_packet(SocketPacketType::Messages, 0)
            .unwrap();
        assert_yaml_snapshot!(
            "edit_init_subscribe",
            socket_packet.intern_and_redact(&mut redactions, ())
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "edit_init_all-2",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn move_folder_of_stuff() {
    run_serve_test("move_folder_of_stuff", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("move_folder_of_stuff_info", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "move_folder_of_stuff_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );

        // Create a directory full of stuff we can move in
        let src_dir = tempdir().unwrap();
        let stuff_path = src_dir.path().join("new-stuff");

        fs::create_dir(&stuff_path).unwrap();

        // Make a bunch of random files in our stuff folder
        for i in 0..10 {
            let file_name = stuff_path.join(format!("{}.txt", i));
            let file_contents = format!("File #{}", i);

            fs::write(file_name, file_contents).unwrap();
        }

        // We're hoping that this rename gets picked up as one event. This test
        // will fail otherwise.
        fs::rename(stuff_path, session.path().join("src/new-stuff")).unwrap();

        let socket_packet = session
            .get_api_socket_packet(SocketPacketType::Messages, 0)
            .unwrap();
        assert_yaml_snapshot!(
            "move_folder_of_stuff_subscribe",
            socket_packet.intern_and_redact(&mut redactions, ())
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "move_folder_of_stuff_all-2",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn empty_json_model() {
    run_serve_test("empty_json_model", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("empty_json_model_info", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "empty_json_model_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );

        fs::write(
            session.path().join("src/test.model.json"),
            r#"{"ClassName": "Model"}"#,
        )
        .unwrap();

        let socket_packet = session
            .get_api_socket_packet(SocketPacketType::Messages, 0)
            .unwrap();
        assert_yaml_snapshot!(
            "empty_json_model_subscribe",
            socket_packet.intern_and_redact(&mut redactions, ())
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "empty_json_model_all-2",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
#[ignore = "Rojo does not watch missing, optional files for changes."]
fn add_optional_folder() {
    run_serve_test("add_optional_folder", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("add_optional_folder", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "add_optional_folder_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );

        fs::create_dir(session.path().join("create-later")).unwrap();

        let socket_packet = session
            .get_api_socket_packet(SocketPacketType::Messages, 0)
            .unwrap();
        assert_yaml_snapshot!(
            "add_optional_folder_subscribe",
            socket_packet.intern_and_redact(&mut redactions, ())
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "add_optional_folder_all-2",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn sync_rule_alone() {
    run_serve_test("sync_rule_alone", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("sync_rule_alone_info", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "sync_rule_alone_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn sync_rule_complex() {
    run_serve_test("sync_rule_complex", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("sync_rule_complex_info", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "sync_rule_complex_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn sync_rule_no_extension() {
    run_serve_test("sync_rule_no_extension", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!(
            "sync_rule_no_extension_info",
            redactions.redacted_yaml(info)
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "sync_rule_no_extension_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn no_name_default_project() {
    run_serve_test("no_name_default_project", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!(
            "no_name_default_project_info",
            redactions.redacted_yaml(info)
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "no_name_default_project_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn no_name_project() {
    run_serve_test("no_name_project", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("no_name_project_info", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "no_name_project_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn no_name_top_level_project() {
    run_serve_test("no_name_top_level_project", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!(
            "no_name_top_level_project_info",
            redactions.redacted_yaml(info)
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "no_name_top_level_project_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );

        let project_path = session.path().join("default.project.json");
        let mut project_contents = fs::read_to_string(&project_path).unwrap();
        project_contents.push('\n');
        fs::write(&project_path, project_contents).unwrap();

        // The cursor shouldn't be changing so this snapshot is fine for testing
        // the response.
        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "no_name_top_level_project_all-2",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn sync_rule_no_name_project() {
    run_serve_test("sync_rule_no_name_project", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!(
            "sync_rule_no_name_project_info",
            redactions.redacted_yaml(info)
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "sync_rule_no_name_project_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn ref_properties() {
    run_serve_test("ref_properties", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("ref_properties_info", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "ref_properties_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );

        fs::write(
            session.path().join("ModelTarget.model.json"),
            r#"{
                "className": "Folder",
                "attributes": {
                    "Rojo_Id": "model target 2"
                },
                "children": [
                  {
                    "name": "ModelPointer",
                    "className": "Model",
                    "attributes": {
                      "Rojo_Target_PrimaryPart": "model target 2"
                    }
                  },
                  {
                    "name": "ProjectPointer",
                    "className": "Model",
                    "attributes": {
                      "Rojo_Target_PrimaryPart": "project target"
                    }
                  }
                ]
              }"#,
        )
        .unwrap();

        let socket_packet = session
            .get_api_socket_packet(SocketPacketType::Messages, 0)
            .unwrap();
        assert_yaml_snapshot!(
            "ref_properties_subscribe",
            socket_packet.intern_and_redact(&mut redactions, ())
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "ref_properties_all-2",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn ref_properties_remove() {
    run_serve_test("ref_properties_remove", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("ref_properties_remove_info", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "ref_properties_remove_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );

        fs::remove_file(session.path().join("src/target.model.json")).unwrap();

        let socket_packet = session
            .get_api_socket_packet(SocketPacketType::Messages, 0)
            .unwrap();
        assert_yaml_snapshot!(
            "ref_properties_remove_subscribe",
            socket_packet.intern_and_redact(&mut redactions, ())
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "ref_properties_remove_all-2",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

/// When Ref properties were first implemented, a mistake was made that resulted
/// in Ref properties defined via attributes not being included in patch
/// computation, which resulted in subsequent patches setting those properties
/// to `nil`.
///
/// See: https://github.com/rojo-rbx/rojo/issues/929
#[test]
fn ref_properties_patch_update() {
    // Reusing ref_properties is fun and easy.
    run_serve_test("ref_properties", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!(
            "ref_properties_patch_update_info",
            redactions.redacted_yaml(info)
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "ref_properties_patch_update_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );

        let target_path = session.path().join("ModelTarget.model.json");

        // Inserting scale just to force the change processor to run
        fs::write(
            target_path,
            r#"{
            "id": "model target",
            "className": "Folder",
            "children": [
                {
                    "name": "ModelPointer",
                    "className": "Model",
                    "attributes": {
                        "Rojo_Target_PrimaryPart": "model target"
                    },
                    "properties": {
                        "Scale": 1
                    }
                }
            ]
        }"#,
        )
        .unwrap();

        let socket_packet = session
            .get_api_socket_packet(SocketPacketType::Messages, 0)
            .unwrap();
        assert_yaml_snapshot!(
            "ref_properties_patch_update_subscribe",
            socket_packet.intern_and_redact(&mut redactions, ())
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "ref_properties_patch_update_all-2",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn model_pivot_migration() {
    run_serve_test("pivot_migration", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("pivot_migration_info", redactions.redacted_yaml(info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "pivot_migration_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );

        let project_path = session.path().join("default.project.json");

        fs::write(
            project_path,
            r#"{
            "name": "pivot_migration",
            "tree": {
                "$className": "DataModel",
                "Workspace": {
                    "Model": {
                        "$className": "Model"
                    },
                    "Tool": {
                        "$path": "Tool.model.json"
                    },
                    "Actor": {
                        "$className": "Actor"
                    }
                }
            }
        }"#,
        )
        .unwrap();

        let socket_packet = session
            .get_api_socket_packet(SocketPacketType::Messages, 0)
            .unwrap();
        assert_yaml_snapshot!(
            "model_pivot_migration_all",
            socket_packet.intern_and_redact(&mut redactions, ())
        );

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "model_pivot_migration_all-2",
            read_response.intern_and_redact(&mut redactions, root_id)
        );
    });
}

#[test]
fn meshpart_with_id() {
    run_serve_test("meshpart_with_id", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("meshpart_with_id_info", redactions.redacted_yaml(&info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "meshpart_with_id_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );

        // This is a bit awkward, but it's fine.
        let (meshpart, _) = read_response
            .instances
            .iter()
            .find(|(_, inst)| inst.class_name == "MeshPart")
            .unwrap();
        let (objectvalue, _) = read_response
            .instances
            .iter()
            .find(|(_, inst)| inst.class_name == "ObjectValue")
            .unwrap();

        let body = session
            .post_api_serialize(&[*meshpart, *objectvalue], info.session_id)
            .unwrap()
            .bytes()
            .unwrap();
        let serialize_response: SerializeResponse =
            deserialize_msgpack(&body).expect("Server returned malformed response");

        // We don't assert a snapshot on the SerializeResponse because the model includes the
        // Refs from the DOM as names, which means it will obviously be different every time
        // this code runs. Still, we ensure that the SessionId is right at least.
        assert_eq!(serialize_response.session_id, info.session_id);

        let model = serialize_to_xml_model(&serialize_response, &redactions);
        assert_snapshot!("meshpart_with_id_serialize_model", model);
    });
}

#[test]
fn serialize_missing_id() {
    run_serve_test("empty", |session, _| {
        let info = session.get_api_rojo().unwrap();
        let missing_id = Ref::new();

        let response = session
            .post_api_serialize(&[missing_id], info.session_id)
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    });
}

#[test]
fn forced_parent() {
    run_serve_test("forced_parent", |session, mut redactions| {
        let info = session.get_api_rojo().unwrap();
        let root_id = info.root_instance_id;

        assert_yaml_snapshot!("forced_parent_info", redactions.redacted_yaml(&info));

        let read_response = session.get_api_read(root_id).unwrap();
        assert_yaml_snapshot!(
            "forced_parent_all",
            read_response.intern_and_redact(&mut redactions, root_id)
        );

        let body = session
            .post_api_serialize(&[root_id], info.session_id)
            .unwrap()
            .bytes()
            .unwrap();
        let serialize_response: SerializeResponse =
            deserialize_msgpack(&body).expect("Server returned malformed response");

        assert_eq!(serialize_response.session_id, info.session_id);

        let model = serialize_to_xml_model(&serialize_response, &redactions);
        assert_snapshot!("forced_parent_serialize_model", model);
    });
}

/// A change to the source of a script, as the plugin sends it.
fn source_update(id: Ref, source: &str) -> InstanceUpdate {
    let mut changed_properties = UstrMap::default();
    changed_properties.insert(ustr("Source"), Some(Variant::String(source.to_owned())));

    InstanceUpdate {
        id,
        changed_name: None,
        changed_class_name: None,
        changed_properties,
        changed_metadata: None,
    }
}

/// What reaches the files when Studio wins the initial sync is whatever
/// `/api/write` does with the differences the plugin sends back, which this
/// pins down: the sources of scripts that have a file of their own, and
/// nothing else.
#[test]
fn write_only_puts_script_sources_in_files() {
    run_serve_test("scripts", |session, _redactions| {
        let info = session.get_api_rojo().unwrap();
        let read_response = session.get_api_read(info.root_instance_id).unwrap();

        let id_of = |name: &str| {
            read_response
                .instances
                .values()
                .find(|instance| instance.name == name)
                .unwrap_or_else(|| panic!("the project should have an instance named {name}"))
                .id
        };
        let foo = id_of("foo");
        let bar = id_of("bar");

        let foo_path = session.path().join("src/foo.lua");
        let bar_path = session.path().join("src/bar.server.lua");
        let bar_source = fs::read_to_string(&bar_path).unwrap();

        // What the plugin sends when Studio wins: the properties of instances
        // that differ, and the instances the files have that Studio doesn't
        // as removed.
        let mut foo_update = source_update(foo, "return 'from Studio'");
        foo_update
            .changed_properties
            .insert(ustr("Disabled"), Some(Variant::Bool(true)));
        foo_update.changed_name = Some("renamed".to_owned());

        let status = session.post_api_write(&WriteRequest {
            session_id: info.session_id,
            removed: vec![bar],
            added: HashMap::new(),
            updated: vec![foo_update],
        });
        assert_eq!(status, StatusCode::OK);

        // The request is answered before it's carried out.
        for _ in 0..100 {
            if fs::read_to_string(&foo_path).unwrap() == "return 'from Studio'" {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            fs::read_to_string(&foo_path).unwrap(),
            "return 'from Studio'",
            "the source of a script should be written to its file"
        );

        // Nothing is deleted, renamed or created for anything else that was
        // sent.
        thread::sleep(Duration::from_millis(300));
        assert_eq!(fs::read_to_string(&bar_path).unwrap(), bar_source);
        let mut files: Vec<String> = fs::read_dir(session.path().join("src"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        assert_eq!(files, ["bar.server.lua", "foo.lua"]);
    });
}

/// A script that is the `init` file of a directory has no file of its own as
/// far as `/api/write` is concerned, so Studio winning doesn't reach it.
#[test]
fn write_does_not_reach_init_scripts() {
    run_serve_test("edit_init", |session, _redactions| {
        let info = session.get_api_rojo().unwrap();

        let init_path = session.path().join("src/init.lua");
        let init_source = fs::read_to_string(&init_path).unwrap();
        let project_path = session.path().join("default.project.json");
        let project_source = fs::read_to_string(&project_path).unwrap();

        let status = session.post_api_write(&WriteRequest {
            session_id: info.session_id,
            removed: Vec::new(),
            added: HashMap::new(),
            updated: vec![source_update(info.root_instance_id, "return 'from Studio'")],
        });
        assert_eq!(status, StatusCode::OK);

        thread::sleep(Duration::from_millis(500));
        assert_eq!(fs::read_to_string(&init_path).unwrap(), init_source);
        // The root of a project is tracked by its project file, which must
        // never be taken for the file of the script.
        assert_eq!(
            fs::read_to_string(&project_path).unwrap(),
            project_source,
            "the project file should be left alone"
        );
        session
            .get_api_rojo()
            .expect("the server should keep running");
    });
}

/// Lists the paths of everything in the tree that isn't a folder, sorted.
fn paths_in_tree(session: &TestServeSession, root_id: Ref) -> Vec<String> {
    let response = session.get_api_read(root_id).unwrap();

    let mut paths: Vec<String> = response
        .instances
        .values()
        .filter(|instance| instance.class_name == "ModuleScript")
        .map(|instance| {
            let mut path = instance.name.to_string();
            let mut current = instance;
            while let Some(parent) = response.instances.get(&current.parent) {
                if parent.id == root_id {
                    break;
                }
                path = format!("{}/{path}", parent.name);
                current = parent;
            }
            path
        })
        .collect();
    paths.sort();
    paths
}

/// Several file system events can come from one change, so this waits until the
/// tree is what it should become rather than for a number of messages.
fn wait_for_paths(session: &TestServeSession, root_id: Ref, expected: &[&str]) {
    let mut paths = Vec::new();
    for _ in 0..100 {
        paths = paths_in_tree(session, root_id);
        if paths == expected {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(paths, expected);
}

/// Waits until the module with this name has this source.
fn wait_for_source(session: &TestServeSession, root_id: Ref, name: &str, source: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let response = session.get_api_read(root_id).unwrap();
        let current = response
            .instances
            .values()
            .find(|instance| instance.name == name && instance.class_name == "ModuleScript")
            .and_then(
                |instance| match instance.properties.get(&ustr("Source"))?.as_ref() {
                    Variant::String(source) => Some(source.clone()),
                    _ => None,
                },
            );

        if current.as_deref() == Some(source) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{name} has {current:?} instead of {source:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn realm() {
    run_serve_test("realm", |session, _redactions| {
        let root_id = session.get_api_rojo().unwrap().root_instance_id;
        let src = session.path().join("src");

        let client = "ReplicatedStorage/Modules/Both/Client/ClientModule";
        let shared = "ReplicatedStorage/Modules/Both/Shared/SharedModule";
        let other = "ReplicatedStorage/Modules/SharedOnly/OtherModule";
        let server = "ServerScriptService/Modules/Both/Server/ServerModule";
        wait_for_paths(&session, root_id, &[client, shared, other, server]);

        // The server's part has no SharedOnly folder yet.
        let new_folder = src.join("SharedOnly/Deep/Server");
        fs::create_dir_all(&new_folder).unwrap();
        fs::write(new_folder.join("New.luau"), "return 1").unwrap();
        let new = "ServerScriptService/Modules/SharedOnly/Deep/Server/New";
        wait_for_paths(&session, root_id, &[client, shared, other, server, new]);

        // Neither side takes a file of the other when a folder that they both
        // have changes.
        fs::write(src.join("Both/Beside.luau"), "return 2").unwrap();
        fs::write(src.join("Both/Server/Beside.luau"), "return 3").unwrap();
        let beside = "ReplicatedStorage/Modules/Both/Beside";
        let server_beside = "ServerScriptService/Modules/Both/Server/Beside";
        wait_for_paths(
            &session,
            root_id,
            &[beside, client, shared, other, server_beside, server, new],
        );

        // A directory that is moved in as a whole is one event.
        let staging = tempdir().unwrap();
        let feature = staging.path().join("Moved");
        fs::create_dir_all(feature.join("Server")).unwrap();
        fs::write(feature.join("Server/MovedServer.luau"), "return 4").unwrap();
        fs::write(feature.join("MovedShared.luau"), "return 5").unwrap();
        fs::rename(&feature, src.join("SharedOnly/Moved")).unwrap();
        let moved_shared = "ReplicatedStorage/Modules/SharedOnly/Moved/MovedShared";
        let moved_server = "ServerScriptService/Modules/SharedOnly/Moved/Server/MovedServer";
        wait_for_paths(
            &session,
            root_id,
            &[
                beside,
                client,
                shared,
                moved_shared,
                other,
                server_beside,
                server,
                new,
                moved_server,
            ],
        );

        fs::remove_dir_all(src.join("SharedOnly")).unwrap();
        wait_for_paths(
            &session,
            root_id,
            &[beside, client, shared, server_beside, server],
        );
    });
}

/// Changes that arrive together are handled together, and nothing may get lost
/// between files that are created, changed and deleted again.
#[test]
fn burst_of_changes() {
    run_serve_test("realm", |session, _redactions| {
        let root_id = session.get_api_rojo().unwrap().root_instance_id;
        let src = session.path().join("src");
        let mut expected: Vec<String> = [
            "ReplicatedStorage/Modules/Both/Client/ClientModule",
            "ReplicatedStorage/Modules/Both/Shared/SharedModule",
            "ReplicatedStorage/Modules/SharedOnly/OtherModule",
            "ServerScriptService/Modules/Both/Server/ServerModule",
        ]
        .map(str::to_owned)
        .into();

        for index in 0..20 {
            let folder = src.join(format!("Burst{index:02}"));
            fs::create_dir_all(folder.join("Server")).unwrap();
            for version in 0..3 {
                let source = format!("return {version}");
                fs::write(folder.join("Shared.luau"), &source).unwrap();
                fs::write(folder.join("Server/Secret.luau"), &source).unwrap();
                fs::write(src.join("Both/Shared/SharedModule.luau"), &source).unwrap();
            }

            if index % 2 == 0 {
                fs::remove_dir_all(&folder).unwrap();
            } else {
                expected.push(format!("ReplicatedStorage/Modules/Burst{index:02}/Shared"));
                expected.push(format!(
                    "ServerScriptService/Modules/Burst{index:02}/Server/Secret"
                ));
            }
        }

        expected.sort();
        let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
        wait_for_paths(&session, root_id, &expected);

        // The last version of every file is the one that's kept.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let response = session.get_api_read(root_id).unwrap();
            let outdated: Vec<_> = response
                .instances
                .values()
                .filter(|instance| {
                    ["Shared", "Secret", "SharedModule"].contains(&instance.name.as_ref())
                        && instance.class_name == "ModuleScript"
                })
                .filter(|instance| !format!("{:?}", instance.properties).contains("return 2"))
                .map(|instance| instance.name.to_string())
                .collect();

            if outdated.is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "Outdated: {outdated:?}");
            thread::sleep(Duration::from_millis(50));
        }
    });
}

/// Whether a directory is split decides which side a module inside of it is on,
/// so modules have to move when that changes.
#[test]
fn realm_of_modules_changes() {
    run_serve_test("realm", |session, _redactions| {
        let root_id = session.get_api_rojo().unwrap().root_instance_id;
        let src = session.path().join("src");
        let wait_for = |shared: &[&str], server: &[&str]| {
            let shared = shared
                .iter()
                .map(|path| format!("ReplicatedStorage/Modules/{path}"));
            let server = server
                .iter()
                .map(|path| format!("ServerScriptService/Modules/{path}"));
            let mut expected: Vec<String> = shared.chain(server).collect();
            expected.sort();
            let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
            wait_for_paths(&session, root_id, &expected);
        };

        let client = "Both/Client/ClientModule";
        let shared = "Both/Shared/SharedModule";
        let server = "Both/Server/ServerModule";
        let other = "SharedOnly/OtherModule";
        wait_for(&[client, shared, other], &[server]);

        // A module that holds a Server folder is the server's as a whole.
        let init = src.join("Both/init.luau");
        fs::write(&init, "return 1").unwrap();
        wait_for(&[other], &["Both", client, shared, server]);

        // It's a folder again, which is split.
        fs::remove_file(&init).unwrap();
        wait_for(&[client, shared, other], &[server]);

        // Without its Server folder, the module is shared.
        fs::write(&init, "return 1").unwrap();
        wait_for(&[other], &["Both", client, shared, server]);
        fs::remove_dir_all(src.join("Both/Server")).unwrap();
        wait_for(&["Both", client, shared, other], &[]);

        // A Server folder anywhere inside of it takes it to the server again.
        let new_server = src.join("Both/Shared/Server");
        fs::create_dir(&new_server).unwrap();
        fs::write(new_server.join("New.luau"), "return 1").unwrap();
        wait_for(
            &[other],
            &["Both", client, shared, "Both/Shared/Server/New"],
        );

        // So does losing the directory that holds it.
        fs::remove_dir_all(src.join("Both/Shared")).unwrap();
        wait_for(&["Both", client, other], &[]);
    });
}

/// Reading a file fails while another program has it open for itself, like
/// antivirus software or a backup. The file doesn't change again when that
/// program is done, so nothing else says that it can be read.
#[cfg(windows)]
#[test]
fn file_that_is_in_use() {
    use std::os::windows::fs::OpenOptionsExt;

    run_serve_test("realm", |session, _redactions| {
        let root_id = session.get_api_rojo().unwrap().root_instance_id;
        let shared = session.path().join("src/Both/Shared");
        let open_exclusively = |path| {
            fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(path)
                .unwrap()
        };

        let changed = shared.join("SharedModule.luau");
        fs::write(&changed, "return 'changed'").unwrap();
        let handle = open_exclusively(&changed);
        thread::sleep(Duration::from_millis(500));
        drop(handle);
        wait_for_source(&session, root_id, "SharedModule", "return 'changed'");

        // New files are read together with the directory they're in, where one
        // that is in use must not keep the other away for good.
        let added = shared.join("Added.luau");
        fs::write(shared.join("Beside.luau"), "return 'beside'").unwrap();
        fs::write(&added, "return 'added'").unwrap();
        let handle = open_exclusively(&added);
        thread::sleep(Duration::from_millis(500));
        drop(handle);
        wait_for_source(&session, root_id, "Beside", "return 'beside'");
        wait_for_source(&session, root_id, "Added", "return 'added'");
    });
}

/// Files that are gone before they're read, like the temporary files of other
/// programs, must not keep the files beside them from being added.
#[test]
fn files_that_vanish() {
    run_serve_test("realm", |session, _redactions| {
        let root_id = session.get_api_rojo().unwrap().root_instance_id;
        let src = session.path().join("src");

        // Makes listing and reading the directory take a while.
        for index in 0..60 {
            fs::write(src.join(format!("Old{index}.luau")), "return 1").unwrap();
        }

        for round in 0..10 {
            let name = format!("New{round}");
            fs::write(src.join(format!("{name}.luau")), "return 'new'").unwrap();

            let start = Instant::now();
            for index in 0.. {
                let temporary = src.join(format!("Temporary{index}.luau"));
                fs::write(&temporary, "return 1").unwrap();
                fs::remove_file(&temporary).unwrap();
                if start.elapsed() > Duration::from_millis(100) {
                    break;
                }
            }

            wait_for_source(&session, root_id, &name, "return 'new'");
        }
    });
}

/// Some programs replace a file by deleting it first. The project file is what
/// the root of the tree comes from, which can't be deleted with it.
#[test]
fn project_file_that_is_briefly_gone() {
    run_serve_test("realm", |session, _redactions| {
        let root_id = session.get_api_rojo().unwrap().root_instance_id;
        let project = session.path().join("default.project.json");
        let contents = fs::read_to_string(&project).unwrap();

        fs::remove_file(&project).unwrap();
        thread::sleep(Duration::from_millis(1500));

        // Changes that are made without it still arrive.
        let module = session.path().join("src/Both/Shared/SharedModule.luau");
        fs::write(&module, "return 'without project'").unwrap();
        wait_for_source(
            &session,
            root_id,
            "SharedModule",
            "return 'without project'",
        );

        fs::write(&project, contents.replace("\"Modules\"", "\"Renamed\"")).unwrap();
        wait_for_paths(
            &session,
            root_id,
            &[
                "ReplicatedStorage/Renamed/Both/Client/ClientModule",
                "ReplicatedStorage/Renamed/Both/Shared/SharedModule",
                "ReplicatedStorage/Renamed/SharedOnly/OtherModule",
                "ServerScriptService/Renamed/Both/Server/ServerModule",
            ],
        );

        // It's watched like before.
        fs::write(&project, &contents).unwrap();
        wait_for_paths(
            &session,
            root_id,
            &[
                "ReplicatedStorage/Modules/Both/Client/ClientModule",
                "ReplicatedStorage/Modules/Both/Shared/SharedModule",
                "ReplicatedStorage/Modules/SharedOnly/OtherModule",
                "ServerScriptService/Modules/Both/Server/ServerModule",
            ],
        );
    });
}

/// A client that subscribes late gets messages about instances that are gone by
/// then.
#[test]
fn added_and_removed_before_subscribing() {
    run_serve_test("realm", |session, _redactions| {
        let root_id = session.get_api_rojo().unwrap().root_instance_id;
        let paths = [
            "ReplicatedStorage/Modules/Both/Client/ClientModule",
            "ReplicatedStorage/Modules/Both/Shared/SharedModule",
            "ReplicatedStorage/Modules/SharedOnly/OtherModule",
            "ServerScriptService/Modules/Both/Server/ServerModule",
        ];
        let extra = session.path().join("src/Both/Client/A.luau");
        fs::write(&extra, "return 1").unwrap();
        wait_for_source(&session, root_id, "A", "return 1");
        fs::remove_file(&extra).unwrap();
        wait_for_paths(&session, root_id, &paths);

        session
            .get_api_socket_packet(SocketPacketType::Messages, 0)
            .unwrap();
        wait_for_paths(&session, root_id, &paths);
    });
}

/// A clean build deletes the directory that is watched, which takes the watch
/// with it. The one that is made after it has to be watched as well.
#[test]
fn watched_directory_that_is_replaced() {
    run_serve_test("scripts", |session, _redactions| {
        let root_id = session.get_api_rojo().unwrap().root_instance_id;
        let src = session.path().join("src");
        let foo = src.join("foo.lua");

        // Nothing notices that it was gone, unless it was for a while.
        for pause in [0, 2500] {
            fs::remove_dir_all(&src).unwrap();
            thread::sleep(Duration::from_millis(pause));

            let recreated = format!("return 'recreated {pause}'");
            create_dir_when_deleted(&src);
            fs::write(&foo, &recreated).unwrap();
            wait_for_source(&session, root_id, "foo", &recreated);

            // Enough time to find out that it's another directory.
            thread::sleep(Duration::from_millis(2500));
            let changed = format!("return 'changed {pause}'");
            fs::write(&foo, &changed).unwrap();
            wait_for_source(&session, root_id, "foo", &changed);
        }
    });
}

/// Windows only lets go of a deleted directory once nothing has it open
/// anymore, which can be a moment later.
fn create_dir_when_deleted(path: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Err(err) = fs::create_dir(path) {
        assert!(Instant::now() < deadline, "{err}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// The cursor counts the changes of one server. A plugin that comes with that
/// of another one would wait for changes that it never hears about.
#[test]
fn sockets_refuse_clients_of_another_session() {
    use hyper_tungstenite::tungstenite::connect;

    run_serve_test("empty", |session, _redactions| {
        let session_id = session.get_api_rojo().unwrap().session_id;
        let connects =
            |path: &str| connect(format!("ws://localhost:{}/api/{path}", session.port())).is_ok();

        for socket in ["socket", "assets/socket"] {
            assert!(connects(&format!("{socket}/0")));
            assert!(connects(&format!("{socket}/0?sessionId={session_id}")));
            assert!(!connects(&format!("{socket}/50")));
            assert!(!connects(&format!(
                "{socket}/0?sessionId=00000000-0000-0000-0000-000000000000"
            )));
        }
    });
}

/// Properties go back to their defaults when a file no longer sets them. A
/// plugin can't see a property without a value.
#[test]
fn removed_properties_get_their_defaults() {
    run_serve_test("scripts", |session, _redactions| {
        let root_id = session.get_api_rojo().unwrap().root_instance_id;
        let model = session.path().join("src/model.model.json");
        fs::write(
            &model,
            r#"{
                "className": "Part",
                "properties": { "Transparency": 0.5, "Anchored": true },
                "attributes": { "Speed": 5 }
            }"#,
        )
        .unwrap();
        let has_model = || {
            let response = session.get_api_read(root_id).unwrap();
            let has_model = response.instances.values().any(|inst| inst.name == "model");
            has_model
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !has_model() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(50));
        }

        fs::write(&model, r#"{ "className": "Part" }"#).unwrap();
        let packet = session
            .get_api_socket_packet(SocketPacketType::Messages, 1)
            .unwrap();

        let SocketPacketBody::Messages(body) = packet.body;
        let changed = &body.messages[0].updated[0].changed_properties;
        assert_eq!(
            changed.get(&ustr("Transparency")),
            Some(&Some(Variant::Float32(0.0)))
        );
        assert_eq!(
            changed.get(&ustr("Anchored")),
            Some(&Some(Variant::Bool(false)))
        );
        assert_eq!(
            changed.get(&ustr("Attributes")),
            Some(&Some(Variant::Attributes(Default::default())))
        );
    });
}
