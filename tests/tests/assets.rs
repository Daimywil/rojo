//! End-to-end tests for syncing assets declared with `$assets`.

use std::{
    fs,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use rbx_dom_weak::{types::Ref, InstanceBuilder, WeakDom};
use tempfile::tempdir;

use librojo::{
    web_api::{
        AssetContents, AssetHash, AssetWriteOp, AssetsApplyRequest, AssetsKnownRequest,
        AssetsKnownResponse, AssetsOkResponse, AssetsPlanRequest, AssetsPlanResponse,
        AssetsReadRequest, AssetsReadResponse, AssetsSessionRequest, AssetsStageRequest,
        AssetsWriteRequest, AssetsWriteResponse,
    },
    AssetPlanAction, AssetPlanReason, SessionId,
};

use crate::rojo_test::{
    io_util::{get_working_dir_path, ROJO_PATH},
    serve_util::{run_serve_test, TestServeSession},
};

/// Serializes a part the way Studio does, with compressed chunks.
fn studio_model(name: &str, transparency: f32) -> Vec<u8> {
    let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
    let part = dom.insert(
        dom.root_ref(),
        InstanceBuilder::new("Part")
            .with_name(name)
            .with_property("Transparency", transparency),
    );

    let mut output = Vec::new();
    rbx_binary::to_writer(&mut output, &dom, &[part]).unwrap();
    output
}

/// Serializes a part the way asset files are stored, with uncompressed chunks.
fn stored_model(name: &str, transparency: f32) -> Vec<u8> {
    let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
    let part = dom.insert(
        dom.root_ref(),
        InstanceBuilder::new("Part")
            .with_name(name)
            .with_property("Transparency", transparency),
    );

    let mut output = Vec::new();
    rbx_binary::Serializer::new()
        .compression_type(rbx_binary::CompressionType::None)
        .serialize(&mut output, &dom, &[part])
        .unwrap();
    output
}

fn model_name(contents: &[u8]) -> String {
    let dom = rbx_binary::from_reader(contents).unwrap();
    dom.get_by_ref(dom.root().children()[0])
        .unwrap()
        .name
        .clone()
}

fn hash(bytes: &[u8]) -> Vec<u8> {
    blake3::hash(bytes).as_bytes().to_vec()
}

struct Assets<'a> {
    session: &'a TestServeSession,
    session_id: SessionId,
    container: Ref,
}

impl Assets<'_> {
    fn write(&self, ops: Vec<AssetWriteOp>) -> AssetsWriteResponse {
        self.session.post_api_assets(
            "write",
            &AssetsWriteRequest {
                session_id: self.session_id,
                client_id: "studio".to_owned(),
                place_id: "1".to_owned(),
                container: self.container,
                ops,
            },
        )
    }

    fn plan(&self, place_id: &str, assets: Vec<AssetHash>) -> AssetsPlanResponse {
        self.plan_with_session(place_id, None, assets)
    }

    fn plan_with_session(
        &self,
        place_id: &str,
        session: Option<&str>,
        assets: Vec<AssetHash>,
    ) -> AssetsPlanResponse {
        self.session.post_api_assets(
            "plan",
            &AssetsPlanRequest {
                session_id: self.session_id,
                client_id: "studio".to_owned(),
                place_id: place_id.to_owned(),
                session: session.map(str::to_owned),
                container: self.container,
                assets,
                skipped: Vec::new(),
                upgrade_files: true,
            },
        )
    }

    fn start_session(&self, place_id: &str, token: &str) {
        let _: AssetsOkResponse = self.session.post_api_assets(
            "session",
            &AssetsSessionRequest {
                session_id: self.session_id,
                place_id: place_id.to_owned(),
                session: token.to_owned(),
            },
        );
    }

    fn read(&self, paths: &[&str]) -> AssetsReadResponse {
        self.session.post_api_assets(
            "read",
            &AssetsReadRequest {
                session_id: self.session_id,
                container: self.container,
                paths: paths.iter().map(|path| path.to_string()).collect(),
            },
        )
    }
}

fn write_op(path: &str, data: Vec<u8>) -> AssetWriteOp {
    AssetWriteOp {
        kind: "write".to_owned(),
        path: path.to_owned(),
        data: Some(data),
        to: None,
    }
}

fn with_assets(callback: impl FnOnce(&TestServeSession, Assets)) {
    run_serve_test("assets", |session, _redactions| {
        let info = session.get_api_rojo().unwrap();
        let assets = session.get_api_assets().unwrap();

        assert_eq!(assets.containers.len(), 1);
        assert_eq!(assets.containers[0].path, "assets");

        // The assets are synced into the instance that declared them.
        let read = session.get_api_read(info.root_instance_id).unwrap();
        let storage = read
            .instances
            .values()
            .find(|instance| instance.name == "ServerStorage")
            .unwrap();
        assert_eq!(assets.containers[0].id, storage.id);

        let assets = Assets {
            session: &session,
            session_id: info.session_id,
            container: storage.id,
        };
        callback(&session, assets);
    });
}

/// Waits for a file to hold what a test expects, since it's written some time
/// after what the test did. Returns what it held when time ran out otherwise.
fn wait_for_file(path: &Path, expected: impl Fn(&str) -> bool) -> String {
    let started = Instant::now();

    loop {
        let contents = fs::read_to_string(path).unwrap_or_default();
        if expected(&contents) || started.elapsed() > Duration::from_secs(20) {
            return contents;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn studio_writes_are_stored_losslessly() {
    with_assets(|session, assets| {
        let model = studio_model("Rock", 0.5);
        let response = assets.write(vec![write_op("Maps/Rock.rbxm", model.clone())]);
        assert!(response.failures.is_empty());

        let file = session.path().join("assets").join("Maps").join("Rock.rbxm");
        let on_disk = fs::read(&file).unwrap();

        // The file is exactly what was sent, except that its chunks are stored
        // uncompressed so git can delta-compress them.
        assert_eq!(on_disk, stored_model("Rock", 0.5));
        assert_eq!(model_name(&on_disk), "Rock");

        // Studio's version is what was last synced, so nothing needs to happen.
        let plan = assets.plan(
            "1",
            vec![AssetHash {
                path: "Maps/Rock.rbxm".to_owned(),
                hash: hash(&model),
            }],
        );
        assert!(plan.need_upload.is_empty());
        assert!(plan.actions.is_empty());
        assert!(!plan.first_sync);
    });
}

#[test]
fn file_changes_are_streamed_to_clients() {
    with_assets(|session, assets| {
        let model = studio_model("Rock", 0.5);
        assets.write(vec![write_op("Rock.rbxm", model.clone())]);

        let cursor = session.get_api_assets().unwrap().message_cursor;

        // Change the file like `git checkout` would.
        let file = session.path().join("assets").join("Rock.rbxm");
        fs::write(&file, stored_model("Pebble", 1.0)).unwrap();

        let packet = session.get_api_assets_socket_change(cursor).unwrap();
        assert_eq!(packet.changes.len(), 1);
        assert_eq!(packet.changes[0].path, "Rock.rbxm");
        assert_eq!(packet.changes[0].container, assets.container);
        assert!(!packet.changes[0].removed);
        assert_eq!(packet.changes[0].origin, None);

        // Studio hasn't changed the asset since, so the file wins.
        let plan = assets.plan(
            "1",
            vec![AssetHash {
                path: "Rock.rbxm".to_owned(),
                hash: hash(&model),
            }],
        );
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].action, AssetPlanAction::ToStudio);

        let read = assets.read(&["Rock.rbxm"]);
        assert_eq!(read.files.len(), 1);
        assert_eq!(model_name(&read.files[0].data), "Pebble");
        assert_eq!(read.files[0].hash, hash(&fs::read(&file).unwrap()));
    });
}

#[test]
fn deleted_files_are_streamed_to_clients() {
    with_assets(|session, assets| {
        assets.write(vec![write_op("Dir/Rock.rbxm", studio_model("Rock", 0.5))]);
        let cursor = session.get_api_assets().unwrap().message_cursor;

        fs::remove_dir_all(session.path().join("assets").join("Dir")).unwrap();

        let packet = session.get_api_assets_socket_change(cursor).unwrap();
        assert_eq!(packet.changes[0].path, "Dir/Rock.rbxm");
        assert!(packet.changes[0].removed);
    });
}

#[test]
fn first_sync_exports_studio_assets() {
    with_assets(|session, assets| {
        let tree = studio_model("Tree", 0.0);
        let studio = vec![AssetHash {
            path: "Trees/Tree.rbxm".to_owned(),
            hash: hash(&tree),
        }];

        let plan = assets.plan("1", studio.clone());
        assert!(plan.first_sync);
        assert_eq!(plan.need_upload, vec!["Trees/Tree.rbxm".to_owned()]);

        let _: AssetsOkResponse = session.post_api_assets(
            "stage",
            &AssetsStageRequest {
                session_id: assets.session_id,
                client_id: "studio".to_owned(),
                container: assets.container,
                assets: vec![AssetContents {
                    path: "Trees/Tree.rbxm".to_owned(),
                    data: tree.clone(),
                }],
            },
        );

        let plan = assets.plan("1", studio.clone());
        assert!(plan.need_upload.is_empty());
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].action, AssetPlanAction::ToFs);

        let _: AssetsOkResponse = session.post_api_assets(
            "apply",
            &AssetsApplyRequest {
                session_id: assets.session_id,
                client_id: "studio".to_owned(),
                place_id: "1".to_owned(),
                container: assets.container,
                to_fs: vec!["Trees/Tree.rbxm".to_owned()],
                delete_fs: Vec::new(),
            },
        );

        let file = session
            .path()
            .join("assets")
            .join("Trees")
            .join("Tree.rbxm");
        assert_eq!(model_name(&fs::read(file).unwrap()), "Tree");

        let plan = assets.plan("1", studio);
        assert!(plan.actions.is_empty());
        assert!(!plan.first_sync);
    });
}

#[test]
fn files_from_before_a_studio_update_are_brought_up_to_date() {
    with_assets(|session, assets| {
        let file = session.path().join("assets").join("Rock.rbxm");
        let response = assets.write(vec![write_op("Rock.rbxm", studio_model("Rock", 0.5))]);
        assert!(response.failures.is_empty());
        let before = fs::read(&file).unwrap();

        // Studio was updated and saves a property it didn't save before. The
        // asset serializes differently now, though nobody changed it.
        let updated = {
            let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
            let part = dom.insert(
                dom.root_ref(),
                InstanceBuilder::new("Part")
                    .with_name("Rock")
                    .with_property("Transparency", 0.5f32)
                    .with_property("PropertyFromNewerStudio", false),
            );

            let mut output = Vec::new();
            rbx_binary::to_writer(&mut output, &dom, &[part]).unwrap();
            output
        };
        let studio = vec![AssetHash {
            path: "Rock.rbxm".to_owned(),
            hash: hash(&updated),
        }];

        let plan = |upgrade_files: bool| -> AssetsPlanResponse {
            session.post_api_assets(
                "plan",
                &AssetsPlanRequest {
                    session_id: assets.session_id,
                    client_id: "studio".to_owned(),
                    place_id: "1".to_owned(),
                    session: None,
                    container: assets.container,
                    assets: studio.clone(),
                    skipped: Vec::new(),
                    upgrade_files,
                },
            )
        };

        assert_eq!(plan(true).need_upload, vec!["Rock.rbxm".to_owned()]);
        let _: AssetsOkResponse = session.post_api_assets(
            "stage",
            &AssetsStageRequest {
                session_id: assets.session_id,
                client_id: "studio".to_owned(),
                container: assets.container,
                assets: vec![AssetContents {
                    path: "Rock.rbxm".to_owned(),
                    data: updated.clone(),
                }],
            },
        );

        // The file is written to give it the property, and the plan says
        // that's why, so the plugin can tell it from an edit.
        let upgrade = plan(true);
        assert!(upgrade.need_upload.is_empty());
        assert_eq!(upgrade.actions.len(), 1);
        assert_eq!(upgrade.actions[0].action, AssetPlanAction::ToFs);
        assert_eq!(
            upgrade.actions[0].reason,
            Some(AssetPlanReason::NewProperties)
        );
        assert_eq!(fs::read(&file).unwrap(), before);

        let _: AssetsOkResponse = session.post_api_assets(
            "apply",
            &AssetsApplyRequest {
                session_id: assets.session_id,
                client_id: "studio".to_owned(),
                place_id: "1".to_owned(),
                container: assets.container,
                to_fs: vec!["Rock.rbxm".to_owned()],
                delete_fs: Vec::new(),
            },
        );

        let after = fs::read(&file).unwrap();
        assert_ne!(after, before);
        let dom = rbx_binary::from_reader(after.as_slice()).unwrap();
        let rock = dom.get_by_ref(dom.root().children()[0]).unwrap();
        assert!(rock
            .properties
            .keys()
            .any(|name| name.as_str() == "PropertyFromNewerStudio"));

        // Nothing is left to do, whether files are brought up to date or not.
        for upgrade_files in [true, false] {
            let plan = plan(upgrade_files);
            assert!(plan.need_upload.is_empty());
            assert!(plan.actions.is_empty());
        }
    });
}

#[test]
fn places_can_leave_files_from_before_a_studio_update_alone() {
    with_assets(|session, assets| {
        let file = session.path().join("assets").join("Rock.rbxm");
        let response = assets.write(vec![write_op("Rock.rbxm", studio_model("Rock", 0.5))]);
        assert!(response.failures.is_empty());
        let before = fs::read(&file).unwrap();

        let updated = {
            let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
            let part = dom.insert(
                dom.root_ref(),
                InstanceBuilder::new("Part")
                    .with_name("Rock")
                    .with_property("Transparency", 0.5f32)
                    .with_property("PropertyFromNewerStudio", false),
            );

            let mut output = Vec::new();
            rbx_binary::to_writer(&mut output, &dom, &[part]).unwrap();
            output
        };

        let plan = || -> AssetsPlanResponse {
            session.post_api_assets(
                "plan",
                &AssetsPlanRequest {
                    session_id: assets.session_id,
                    client_id: "studio".to_owned(),
                    place_id: "1".to_owned(),
                    session: None,
                    container: assets.container,
                    assets: vec![AssetHash {
                        path: "Rock.rbxm".to_owned(),
                        hash: hash(&updated),
                    }],
                    skipped: Vec::new(),
                    upgrade_files: false,
                },
            )
        };

        assert_eq!(plan().need_upload, vec!["Rock.rbxm".to_owned()]);
        let _: AssetsOkResponse = session.post_api_assets(
            "stage",
            &AssetsStageRequest {
                session_id: assets.session_id,
                client_id: "studio".to_owned(),
                container: assets.container,
                assets: vec![AssetContents {
                    path: "Rock.rbxm".to_owned(),
                    data: updated.clone(),
                }],
            },
        );

        let plan = plan();
        assert!(plan.need_upload.is_empty());
        assert!(plan.actions.is_empty());
        assert_eq!(fs::read(&file).unwrap(), before);
    });
}

#[test]
fn assets_studio_and_the_files_both_have_are_not_duplicated() {
    with_assets(|session, assets| {
        // The place synced something before, so it isn't new to the server.
        let old = studio_model("Old", 0.0);
        let response = assets.write(vec![write_op("Old.rbxm", old.clone())]);
        assert!(response.failures.is_empty());

        // An asset got into Studio without being synced, like through Team
        // Create, and its file arrived through git. The plugin has no way to
        // tell that the two belong together, so it gives Studio's asset a
        // path that leaves the file alone.
        let wave = studio_model("Wave", 0.5);
        let cursor = session.get_api_assets().unwrap().message_cursor;
        let file = session.path().join("assets").join("Wave.rbxm");
        fs::write(&file, stored_model("Wave", 0.5)).unwrap();
        session.get_api_assets_socket_change(cursor).unwrap();

        let stage = |path: &str| {
            let _: AssetsOkResponse = session.post_api_assets(
                "stage",
                &AssetsStageRequest {
                    session_id: assets.session_id,
                    client_id: "studio".to_owned(),
                    container: assets.container,
                    assets: vec![AssetContents {
                        path: path.to_owned(),
                        data: wave.clone(),
                    }],
                },
            );
        };
        let studio = |wave_path: &str| {
            vec![
                AssetHash {
                    path: "Old.rbxm".to_owned(),
                    hash: hash(&old),
                },
                AssetHash {
                    path: wave_path.to_owned(),
                    hash: hash(&wave),
                },
            ]
        };

        assert_eq!(
            assets.plan("1", studio("Wave~2.rbxm")).need_upload,
            vec!["Wave~2.rbxm".to_owned()]
        );
        stage("Wave~2.rbxm");

        // Going by their paths, each would be copied to the other side. The
        // server says that they're the same asset instead.
        let plan = assets.plan("1", studio("Wave~2.rbxm"));
        assert_eq!(plan.matches.len(), 1);
        assert_eq!(plan.matches[0].studio, "Wave~2.rbxm");
        assert_eq!(plan.matches[0].file, "Wave.rbxm");

        // With the path of its file, Studio's asset is simply in sync.
        assert_eq!(
            assets.plan("1", studio("Wave.rbxm")).need_upload,
            vec!["Wave.rbxm".to_owned()]
        );
        stage("Wave.rbxm");
        let plan = assets.plan("1", studio("Wave.rbxm"));
        assert!(plan.need_upload.is_empty());
        assert!(plan.actions.is_empty());
        assert!(plan.matches.is_empty());
        assert!(!session.path().join("assets").join("Wave~2.rbxm").exists());
    });
}

#[test]
fn known_assets_list_what_a_place_synced() {
    with_assets(|session, assets| {
        let tree = studio_model("Tree", 0.0);
        assets.write(vec![write_op("Trees/Tree~2.rbxm", tree.clone())]);

        let known = |place_id: &str| -> AssetsKnownResponse {
            session.post_api_assets(
                "known",
                &AssetsKnownRequest {
                    session_id: assets.session_id,
                    place_id: place_id.to_owned(),
                    container: assets.container,
                },
            )
        };

        let response = known("1");
        assert_eq!(response.files, vec!["Trees/Tree~2.rbxm".to_owned()]);
        assert_eq!(response.synced.len(), 1);
        assert_eq!(response.synced[0].path, "Trees/Tree~2.rbxm");
        assert_eq!(response.synced[0].hashes.len(), 1);
        assert_eq!(&response.synced[0].hashes[0][..], &hash(&tree)[..16]);

        // Other places see the file, but haven't synced it.
        let response = known("2");
        assert_eq!(response.files.len(), 1);
        assert!(response.synced.is_empty());
    });
}

#[test]
fn places_that_were_not_saved_get_their_assets_back() {
    with_assets(|session, assets| {
        assert!(session
            .get_api_assets()
            .unwrap()
            .session_attribute
            .starts_with("__RojoAssetSync_"));

        // A session syncs an asset that Studio just created, and stores its
        // token in the place.
        let tree = studio_model("Tree", 0.0);
        assets.write(vec![write_op("Tree.rbxm", tree)]);
        assets.start_session("1", "session-a");

        // Studio is closed without saving, so the place doesn't have the token
        // or the asset when it connects again. The file is restored.
        let plan = assets.plan_with_session("1", Some("session-before"), Vec::new());
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].path, "Tree.rbxm");
        assert_eq!(plan.actions[0].action, AssetPlanAction::ToStudio);
        assert_eq!(
            plan.actions[0].reason,
            Some(AssetPlanReason::OutdatedInStudio)
        );

        // If the place was saved, the asset was deleted on purpose or lost,
        // which only the user can tell.
        let plan = assets.plan_with_session("1", Some("session-a"), Vec::new());
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].action, AssetPlanAction::Conflict);
        assert_eq!(
            plan.actions[0].reason,
            Some(AssetPlanReason::MissingInStudio)
        );

        // Either way, the file is still there.
        assert!(session.path().join("assets").join("Tree.rbxm").exists());
    });
}

#[test]
fn unsafe_paths_are_rejected() {
    with_assets(|session, assets| {
        let response = assets.write(vec![
            write_op("../escape.rbxm", studio_model("Evil", 0.0)),
            write_op("CON.rbxm", studio_model("Evil", 0.0)),
            write_op("Broken.rbxm", b"not a model".to_vec()),
        ]);

        assert_eq!(response.failures.len(), 3);
        assert!(!session.path().join("escape.rbxm").exists());
        assert!(!session.path().join("assets").join("Broken.rbxm").exists());
    });
}

#[test]
fn build_includes_assets() {
    let _ = env_logger::try_init();

    let dir = tempdir().unwrap();
    let project = dir.path().join("project");
    let assets = project.join("assets");
    fs::create_dir_all(assets.join("Maps - Bounty").join("Namek")).unwrap();

    fs::write(
        project.join("default.project.json"),
        r#"{
            "name": "assets",
            "tree": {
                "$className": "DataModel",
                "ServerStorage": {
                    "$className": "ServerStorage",
                    "$assets": "assets"
                }
            }
        }"#,
    )
    .unwrap();
    fs::write(
        assets.join("Maps - Bounty").join("Namek").join("Rock.rbxm"),
        stored_model("Rock", 0.5),
    )
    .unwrap();
    fs::write(assets.join("Tree.rbxm"), studio_model("Tree", 0.0)).unwrap();

    let output_path = dir.path().join("place.rbxl");
    let output = Command::new(ROJO_PATH)
        .args([
            "build",
            project.to_str().unwrap(),
            "-o",
            output_path.to_str().unwrap(),
        ])
        .env("RUST_LOG", "error")
        .current_dir(get_working_dir_path())
        .output()
        .expect("Couldn't start Rojo");

    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "Rojo did not exit successfully");

    let place = rbx_binary::from_reader(fs::read(output_path).unwrap().as_slice()).unwrap();
    let find_child = |parent: Ref, name: &str| -> Ref {
        *place
            .get_by_ref(parent)
            .unwrap()
            .children()
            .iter()
            .find(|child| place.get_by_ref(**child).unwrap().name == name)
            .unwrap_or_else(|| panic!("{name} was not built"))
    };

    let storage = find_child(place.root_ref(), "ServerStorage");
    let maps = find_child(storage, "Maps - Bounty");
    let namek = find_child(maps, "Namek");
    let rock = find_child(namek, "Rock");
    find_child(storage, "Tree");

    assert_eq!(place.get_by_ref(maps).unwrap().class, "Folder");
    assert_eq!(place.get_by_ref(rock).unwrap().class, "Part");

    // The asset directory isn't touched by building.
    assert!(!project.join(".rojo").exists());
    assert!(Path::new(&assets).join("Tree.rbxm").exists());
}

#[test]
fn asset_types_are_generated() {
    let _ = env_logger::try_init();

    let dir = tempdir().unwrap();
    let project = dir.path().join("project");
    let assets = project.join("assets");
    fs::create_dir_all(assets.join("Maps - Bounty")).unwrap();

    fs::write(
        project.join("default.project.json"),
        r#"{
            "name": "assets",
            "assetTypes": "src/Assets.d.ts",
            "tree": {
                "$className": "DataModel",
                "ReplicatedStorage": {
                    "Assets": {
                        "$className": "Folder",
                        "$assets": "assets"
                    }
                }
            }
        }"#,
    )
    .unwrap();
    fs::write(
        assets.join("Maps - Bounty").join("Rock.rbxm"),
        stored_model("Rock", 0.5),
    )
    .unwrap();
    fs::write(assets.join("Tree.rbxm"), studio_model("Tree", 0.0)).unwrap();

    let run = |extra_args: &[&str]| {
        let output = Command::new(ROJO_PATH)
            .args(["asset-types", project.to_str().unwrap()])
            .args(extra_args)
            .env("RUST_LOG", "error")
            .current_dir(get_working_dir_path())
            .output()
            .expect("Couldn't start Rojo");

        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        assert!(output.status.success(), "Rojo did not exit successfully");
        String::from_utf8(output.stdout).unwrap()
    };

    // The project says where its asset types go.
    let types_path = project.join("src").join("Assets.d.ts");
    assert!(run(&[]).starts_with("Wrote asset types to "));

    let types = fs::read_to_string(&types_path).unwrap();
    let declarations = "
\tinterface ReplicatedStorage {
\t\treadonly Assets: WithChildren<Folder, {
\t\t\t\"Maps - Bounty\": WithChildren<Folder, {
\t\t\t\tRock: Part;
\t\t\t}>;
\t\t\tTree: Part;
\t\t}>;
\t}
}
";
    assert!(types.ends_with(declarations), "{types}");
    assert!(types.contains("type WithChildren<"), "{types}");

    // Generating them again leaves the file alone.
    let modified = fs::metadata(&types_path).unwrap().modified().unwrap();
    assert!(run(&[]).contains("are up to date"));
    assert_eq!(
        fs::metadata(&types_path).unwrap().modified().unwrap(),
        modified
    );

    // They can be written somewhere else too.
    let other_path = dir.path().join("other.d.ts");
    run(&["--output", other_path.to_str().unwrap()]);
    assert_eq!(fs::read_to_string(other_path).unwrap(), types);
}

#[test]
fn asset_types_need_somewhere_to_go() {
    let _ = env_logger::try_init();

    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("default.project.json"),
        r#"{
            "name": "assets",
            "tree": {
                "$className": "DataModel",
                "ServerStorage": {
                    "$className": "ServerStorage",
                    "$assets": "assets"
                }
            }
        }"#,
    )
    .unwrap();

    let output = Command::new(ROJO_PATH)
        .args(["asset-types", dir.path().to_str().unwrap()])
        .env("RUST_LOG", "error")
        .current_dir(get_working_dir_path())
        .output()
        .expect("Couldn't start Rojo");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("assetTypes"), "{stderr}");
}

#[test]
fn serving_keeps_asset_types_up_to_date() {
    run_serve_test("asset_types", |session, _redactions| {
        let info = session.get_api_rojo().unwrap();
        let containers = session.get_api_assets().unwrap().containers;
        assert_eq!(containers.len(), 1);

        let assets = Assets {
            session: &session,
            session_id: info.session_id,
            container: containers[0].id,
        };

        // The types are there from the start, before there are any assets.
        let types_path = session.path().join("types").join("Assets.d.ts");
        let types = wait_for_file(&types_path, |types| {
            types.contains("readonly Assets: Folder;")
        });
        assert!(types.contains("readonly Assets: Folder;"), "{types}");

        // An edit made in Studio.
        let response = assets.write(vec![write_op("Maps/Rock.rbxm", studio_model("Rock", 0.5))]);
        assert!(response.failures.is_empty());

        let types = wait_for_file(&types_path, |types| types.contains("Rock: Part;"));
        assert!(
            types.contains("\t\t\tMaps: WithChildren<Folder, {\n\t\t\t\tRock: Part;\n\t\t\t}>;\n"),
            "{types}"
        );

        // A change to the files, like `git checkout` makes.
        let file = session.path().join("assets").join("Maps").join("Rock.rbxm");
        fs::write(&file, stored_model("Pebble", 1.0)).unwrap();

        let types = wait_for_file(&types_path, |types| types.contains("Pebble: Part;"));
        assert!(types.contains("Pebble: Part;"), "{types}");
        assert!(!types.contains("Rock: Part;"), "{types}");

        fs::remove_file(&file).unwrap();

        let types = wait_for_file(&types_path, |types| !types.contains("Pebble"));
        assert!(types.contains("readonly Assets: Folder;"), "{types}");
    });
}

#[test]
fn places_sync_their_own_directories() {
    run_serve_test("asset_places", |session, _redactions| {
        let info = session.get_api_rojo().unwrap();

        let read = session.get_api_read(info.root_instance_id).unwrap();
        let workspace = read
            .instances
            .values()
            .find(|instance| instance.name == "Workspace")
            .unwrap()
            .id;

        let paths = |place_id: Option<u64>| -> Vec<String> {
            let assets = match place_id {
                Some(place_id) => session.get_api_assets_for_place(place_id),
                None => session.get_api_assets(),
            };
            let mut paths: Vec<String> = assets
                .unwrap()
                .containers
                .into_iter()
                .map(|container| container.path)
                .collect();
            paths.sort();
            paths
        };

        let container = |place_id: Option<u64>, path: &str| {
            let assets = match place_id {
                Some(place_id) => session.get_api_assets_for_place(place_id),
                None => session.get_api_assets(),
            };
            assets
                .unwrap()
                .containers
                .into_iter()
                .find(|container| container.path == path)
                .unwrap()
        };

        assert_eq!(paths(Some(1)), ["assets", "places/lobby"]);
        assert_eq!(paths(Some(2)), ["assets", "places/lobby"]);
        assert_eq!(paths(Some(3)), ["assets", "places/afk"]);
        // A place in no group, an unpublished place, and a plugin from before
        // places could have their own directories, which doesn't say which
        // place it has open.
        assert_eq!(paths(Some(4)), ["assets"]);
        assert_eq!(paths(Some(0)), ["assets"]);
        assert_eq!(paths(None), ["assets"]);

        // Both directories are synced into Workspace, so they're named by
        // something else.
        let lobby = container(Some(1), "places/lobby");
        let afk = container(Some(3), "places/afk");
        assert_eq!(lobby.instance, workspace);
        assert_eq!(afk.instance, workspace);
        assert_ne!(lobby.id, afk.id);
        assert_ne!(lobby.id, workspace);

        // The directory every place syncs with is still named by its
        // instance, which is where older plugins look for it.
        let shared = container(None, "assets");
        assert_eq!(shared.id, shared.instance);

        let lobby_assets = Assets {
            session: &session,
            session_id: info.session_id,
            container: lobby.id,
        };
        let afk_assets = Assets {
            session: &session,
            session_id: info.session_id,
            container: afk.id,
        };

        // An edit made in Studio in the lobby only reaches the lobby's files.
        let response = lobby_assets.write(vec![write_op("Lobby.rbxm", studio_model("Lobby", 0.5))]);
        assert!(response.failures.is_empty());

        assert!(session.path().join("places/lobby/Lobby.rbxm").is_file());
        assert!(!session.path().join("places/afk/Lobby.rbxm").exists());
        assert!(!session.path().join("assets/Lobby.rbxm").exists());

        // The other place has nothing to sync: neither it nor its directory
        // has any assets.
        let plan = afk_assets.plan("3", Vec::new());
        assert!(plan.need_upload.is_empty());
        assert!(plan.actions.is_empty());

        // The types say which places have the asset, and it isn't a member
        // of Workspace, which the other places would throw for.
        let types_path = session.path().join("types").join("Assets.d.ts");
        let types = wait_for_file(&types_path, |types| types.contains("Lobby: Part;"));
        assert!(
            types.contains(
                "\tinterface Places {\n\
                 \t\tafkWorld: {\n\
                 \t\t\tWorkspace: Workspace;\n\
                 \t\t};\n\
                 \t\tlobby: {\n\
                 \t\t\tWorkspace: WithChildren<Workspace, {\n\
                 \t\t\t\tLobby: Part;\n\
                 \t\t\t}>;\n\
                 \t\t};\n\
                 \t}\n"
            ),
            "{types}"
        );
        assert!(!types.contains("interface Workspace"), "{types}");
    });
}

#[test]
fn build_includes_the_assets_of_one_place() {
    let _ = env_logger::try_init();

    let dir = tempdir().unwrap();
    let project = dir.path().join("project");
    fs::create_dir_all(project.join("places/lobby")).unwrap();
    fs::create_dir_all(project.join("places/afk")).unwrap();
    fs::create_dir_all(project.join("assets")).unwrap();

    fs::write(
        project.join("default.project.json"),
        r#"{
            "name": "asset_places",
            "places": { "lobby": [1, 2], "afkWorld": [3] },
            "tree": {
                "$className": "DataModel",
                "ServerStorage": {
                    "$className": "ServerStorage",
                    "$assets": "assets"
                },
                "Workspace": {
                    "$className": "Workspace",
                    "$assets": { "lobby": "places/lobby", "afkWorld": "places/afk" }
                }
            }
        }"#,
    )
    .unwrap();
    fs::write(
        project.join("assets/Crate.rbxm"),
        stored_model("Crate", 0.0),
    )
    .unwrap();
    fs::write(
        project.join("places/lobby/Lobby.rbxm"),
        stored_model("Lobby", 0.0),
    )
    .unwrap();
    fs::write(
        project.join("places/afk/Island.rbxm"),
        stored_model("Island", 0.0),
    )
    .unwrap();

    // The names of what a build has in Workspace and ServerStorage.
    let build = |place: Option<&str>| -> Result<Vec<String>, String> {
        let output_path = dir.path().join("place.rbxl");
        let mut command = Command::new(ROJO_PATH);
        command.args([
            "build",
            project.to_str().unwrap(),
            "-o",
            output_path.to_str().unwrap(),
        ]);
        if let Some(place) = place {
            command.args(["--place", place]);
        }

        let output = command
            .env("RUST_LOG", "error")
            .current_dir(get_working_dir_path())
            .output()
            .expect("Couldn't start Rojo");

        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned());
        }

        let place = rbx_binary::from_reader(fs::read(output_path).unwrap().as_slice()).unwrap();
        let mut names = Vec::new();
        for service in place.root().children() {
            let service = place.get_by_ref(*service).unwrap();
            for child in service.children() {
                let child = place.get_by_ref(*child).unwrap();
                names.push(format!("{}.{}", service.name, child.name));
            }
        }
        names.sort();
        Ok(names)
    };

    assert_eq!(build(None).unwrap(), ["ServerStorage.Crate"]);
    assert_eq!(
        build(Some("lobby")).unwrap(),
        ["ServerStorage.Crate", "Workspace.Lobby"]
    );
    assert_eq!(
        build(Some("3")).unwrap(),
        ["ServerStorage.Crate", "Workspace.Island"]
    );

    let err = build(Some("match")).unwrap_err();
    assert!(err.contains("afkWorld, lobby"), "{err}");
}
