use std::{
    mem::forget,
    path::PathBuf,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use anyhow::Context;
use clap::Parser;
use futures::future::{self, Either};
use memofs::Vfs;

use crate::{
    assets::{self, AssetTypes},
    serve_session::ServeSession,
};

use super::resolve_path;

/// How long nothing may change before the types are generated again. Assets
/// change in bursts, like when git checks out a branch or a model with many
/// parts is moved in Studio, and compilers that watch the types would check
/// the project again for every file written in between.
const SETTLE_TIME: Duration = Duration::from_millis(200);

/// Generates TypeScript declarations for the assets in a project's `$assets`
/// directories.
#[derive(Debug, Parser)]
pub struct AssetTypesCommand {
    /// Path to the project to generate types for. Defaults to the current
    /// directory.
    #[clap(default_value = "")]
    pub project: PathBuf,

    /// Where to write the declarations. Defaults to the `assetTypes` of the
    /// project.
    ///
    /// Should end in .d.ts.
    #[clap(long, short)]
    pub output: Option<PathBuf>,

    /// Whether to write the declarations again whenever an asset changes.
    #[clap(long)]
    pub watch: bool,
}

impl AssetTypesCommand {
    pub fn run(self) -> anyhow::Result<()> {
        let project_path = resolve_path(&self.project)?;

        let vfs = Vfs::new_default()?;
        vfs.set_watch_enabled(self.watch);

        let started = Instant::now();
        let session = ServeSession::new(vfs, project_path)?;
        log::debug!("Read the project in {:.1?}", started.elapsed());

        let output = match &self.output {
            Some(output) => resolve_path(output)?.into_owned(),
            None => project_output(&session).context(
                "Nowhere to write the asset types to. Set `assetTypes` in the project file \
                 or pass --output.",
            )?,
        };

        let mut updater = Updater::new(&session, output);
        if updater.update(&session)? {
            println!("Wrote asset types to {}", updater.output.display());
        } else {
            println!("Asset types in {} are up to date", updater.output.display());
        }

        if self.watch {
            updater.watch(&session);
        }

        // Avoid dropping ServeSession: it's potentially VERY expensive to drop
        // and we're about to exit anyways.
        forget(session);

        Ok(())
    }
}

/// Where the project of a session wants its asset types, if it does.
fn project_output(session: &ServeSession) -> Option<PathBuf> {
    let output = session.root_project().asset_types.as_ref()?;
    // Going through the components gives the path the separators of the
    // platform, however it's written in the project file.
    Some(session.root_dir().join(output).components().collect())
}

/// Keeps the asset types of a session's project up to date for as long as the
/// session is served, if the project asks for them.
pub(super) fn keep_updated(session: Arc<ServeSession>) {
    let Some(output) = project_output(&session) else {
        return;
    };

    // Reading every asset file takes a moment for a project with many of
    // them, which shouldn't hold up the server.
    let spawned = thread::Builder::new()
        .name("Rojo asset types".to_owned())
        .spawn(move || {
            let mut updater = Updater::new(&session, output);
            updater.update_and_log(&session);
            updater.watch(&session);
        });

    if let Err(err) = spawned {
        log::warn!("Could not start keeping the asset types up to date: {err}");
    }
}

/// Writes the asset types of a session's project to a file.
struct Updater {
    output: PathBuf,
    types: AssetTypes,

    /// Where the assets were when the types were last generated.
    containers: Option<Vec<assets::TypedContainer>>,

    /// How far along the session's changes were when the types were last
    /// generated. They're taken before generating, so that nothing that
    /// changes meanwhile is missed.
    tree_cursor: u32,
    asset_cursor: u32,
}

impl Updater {
    fn new(session: &ServeSession, output: PathBuf) -> Self {
        Self {
            output,
            types: AssetTypes::new(),
            containers: None,
            tree_cursor: session.message_queue().cursor(),
            asset_cursor: session.asset_store().messages().cursor(),
        }
    }

    /// Generates the types and writes them. Returns whether the file changed.
    fn update(&mut self, session: &ServeSession) -> anyhow::Result<bool> {
        // Forgotten until the types are generated, so that a project they can't
        // be generated for is only reported once, and looked at again when it
        // changes.
        self.containers = None;

        let containers = locate(session)?;
        let contents = self.types.generate(session.asset_store(), &containers)?;
        self.containers = Some(containers);

        let started = Instant::now();
        let written = assets::write_if_changed(&self.output, &contents)
            .with_context(|| format!("Could not write {}", self.output.display()))?;
        log::debug!(
            "Compared the asset types with {} in {:.1?}",
            self.output.display(),
            started.elapsed()
        );

        Ok(written)
    }

    fn update_and_log(&mut self, session: &ServeSession) {
        match self.update(session) {
            Ok(true) => log::info!("Wrote asset types to {}", self.output.display()),
            Ok(false) => {}
            Err(err) => log::warn!("Could not update the asset types: {err:#}"),
        }
    }

    /// Updates the types whenever they change, until the session is gone.
    fn watch(&mut self, session: &ServeSession) {
        loop {
            let tree_changed = session.message_queue().subscribe(self.tree_cursor);
            let assets_changed = session
                .asset_store()
                .messages()
                .subscribe(self.asset_cursor);

            let changed = futures::executor::block_on(async {
                match future::select(tree_changed, assets_changed).await {
                    Either::Left((result, _)) => result.map(drop),
                    Either::Right((result, _)) => result.map(drop),
                }
            });

            // A message queue was dropped, so there is nothing left to watch.
            if changed.is_err() {
                return;
            }

            let previous_asset_cursor = self.asset_cursor;
            loop {
                let tree_cursor = session.message_queue().cursor();
                let asset_cursor = session.asset_store().messages().cursor();
                let settled = tree_cursor == self.tree_cursor && asset_cursor == self.asset_cursor;

                self.tree_cursor = tree_cursor;
                self.asset_cursor = asset_cursor;

                if settled {
                    break;
                }
                thread::sleep(SETTLE_TIME);
            }

            // The tree changes with every script that's saved, which only
            // matters here if it moved or renamed what the assets are in.
            if self.asset_cursor == previous_asset_cursor
                && locate(session).ok().as_ref() == self.containers.as_ref()
            {
                continue;
            }

            self.update_and_log(session);
        }
    }
}

fn locate(session: &ServeSession) -> anyhow::Result<Vec<assets::TypedContainer>> {
    assets::locate_containers(&session.tree(), session.asset_store())
}
