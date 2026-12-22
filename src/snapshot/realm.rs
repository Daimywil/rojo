use std::ffi::OsStr;

use serde::{Deserialize, Serialize};

use super::InstanceSnapshot;

/// The name of the folders that hold what only the server may have.
const SERVER_FOLDER_NAME: &str = "Server";

/// The part of a tree that a project node with `$realm` takes, so that one
/// directory can be split over a service that replicates and one that doesn't.
///
/// What's in a folder named `Server` belongs to the server, and everything else
/// is shared. The folders above a `Server` folder exist on both sides. An
/// instance that isn't a folder can't exist on both, so one that holds a
/// `Server` folder belongs to the server as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Realm {
    Server,
    Shared,
}

impl Realm {
    /// Takes this realm's part of an instance, or `None` if it has no part in
    /// it.
    pub fn take(self, mut snapshot: InstanceSnapshot) -> Option<InstanceSnapshot> {
        if snapshot.class_name != "Folder" {
            let taken_by = if holds_server_folder(&snapshot) {
                Realm::Server
            } else {
                Realm::Shared
            };
            if taken_by != self {
                return None;
            }

            self.mark(&mut snapshot);
            return Some(snapshot);
        }

        if snapshot.name == SERVER_FOLDER_NAME {
            // Nothing inside of it has to be split anymore, so it isn't marked.
            return (self == Realm::Server).then_some(snapshot);
        }

        self.take_children(&mut snapshot);

        // The server only needs the folders that lead to something. Shared
        // folders are kept, since an empty directory is a folder as well.
        if self == Realm::Server && snapshot.children.is_empty() {
            return None;
        }

        Some(snapshot)
    }

    /// Takes this realm's part of what's inside of a folder. The instance
    /// itself always stays, and so does everything in it if it isn't a folder.
    pub fn take_children(self, snapshot: &mut InstanceSnapshot) {
        if snapshot.class_name != "Folder" {
            return;
        }

        snapshot.metadata.context.realm = Some(self);
        snapshot.children = std::mem::take(&mut snapshot.children)
            .into_iter()
            .filter_map(|child| self.take(child))
            .collect();
    }

    /// Makes sure that instances are split again when they're snapshotted on
    /// their own, because one of their files changed.
    fn mark(self, snapshot: &mut InstanceSnapshot) {
        snapshot.metadata.context.realm = Some(self);

        // What's inside of an instance that belongs to the server as a whole
        // isn't split.
        if self == Realm::Shared {
            for child in &mut snapshot.children {
                self.mark(child);
            }
        }
    }
}

fn holds_server_folder(snapshot: &InstanceSnapshot) -> bool {
    snapshot.children.iter().any(|child| {
        (child.class_name == "Folder" && child.name == SERVER_FOLDER_NAME)
            || holds_server_folder(child)
    })
}

/// Whether a directory with this name becomes a folder for the server.
pub fn is_server_folder_name(name: &OsStr) -> bool {
    name == OsStr::new(SERVER_FOLDER_NAME)
}

#[cfg(test)]
mod test {
    use super::*;

    fn instance(class: &str, name: &str, children: Vec<InstanceSnapshot>) -> InstanceSnapshot {
        InstanceSnapshot::new()
            .class_name(class)
            .name(name.to_owned())
            .children(children)
    }

    fn folder(name: &str, children: Vec<InstanceSnapshot>) -> InstanceSnapshot {
        instance("Folder", name, children)
    }

    fn module(name: &str) -> InstanceSnapshot {
        instance("ModuleScript", name, Vec::new())
    }

    fn outline(snapshot: &InstanceSnapshot) -> String {
        if snapshot.children.is_empty() {
            return snapshot.name.to_string();
        }
        let children: Vec<String> = snapshot.children.iter().map(outline).collect();
        format!("{}({})", snapshot.name, children.join(" "))
    }

    fn split(snapshot: InstanceSnapshot) -> (Option<String>, Option<String>) {
        let take = |realm: Realm| realm.take(snapshot.clone()).as_ref().map(outline);
        (take(Realm::Shared), take(Realm::Server))
    }

    #[test]
    fn folders_above_a_server_folder_are_on_both_sides() {
        let feature = folder(
            "Feature",
            vec![
                folder("Client", vec![module("A")]),
                folder(
                    "Server",
                    vec![module("B"), folder("Client", vec![module("C")])],
                ),
                module("D"),
            ],
        );

        assert_eq!(
            split(feature),
            (
                Some("Feature(Client(A) D)".to_owned()),
                Some("Feature(Server(B Client(C)))".to_owned())
            )
        );
    }

    #[test]
    fn folders_without_a_server_folder_are_only_shared() {
        assert_eq!(
            split(folder(
                "Feature",
                vec![module("A"), folder("Empty", vec![])]
            )),
            (Some("Feature(A Empty)".to_owned()), None)
        );
    }

    #[test]
    fn instances_that_are_not_folders_stay_whole() {
        let with_server = instance(
            "ModuleScript",
            "Package",
            vec![module("A"), folder("Server", vec![module("B")])],
        );
        assert_eq!(
            split(with_server),
            (None, Some("Package(A Server(B))".to_owned()))
        );

        // A module named Server is not a folder of server modules.
        assert_eq!(split(module("Server")), (Some("Server".to_owned()), None));
    }
}
