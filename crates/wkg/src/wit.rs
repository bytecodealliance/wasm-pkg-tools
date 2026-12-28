//! Args and commands for interacting with WIT files and dependencies
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anstream::eprintln;
use anyhow::Context;
use clap::{Args, Subcommand};
use tempfile::NamedTempFile;
use wasm_pkg_client::caching::{CachingClient, FileCache};
use wasm_pkg_common::package::{PackageRef, Version};
use wasm_pkg_core::wit::WIT_DEPS_DIR;
use wasm_pkg_core::{
    lock::{LOCK_FILE_NAME, LockFile, LockedPackage},
    manifest::{
        MANIFEST_FILE_NAME, Manifest, find_root_manifest_for_wd, workspace::WorkspaceRootConfig,
    },
    resolver::DependencyResolutionMap,
    wit::{self, OutputType},
};

use crate::Common;
use crate::overlay::PublishVerifier;

/// Commands for interacting with wit
#[derive(Debug, Subcommand)]
pub enum WitCommands {
    Build(BuildArgs),
    Fetch(FetchArgs),
    Update(UpdateArgs),
}

impl WitCommands {
    pub async fn run(self) -> anyhow::Result<()> {
        match self {
            WitCommands::Build(args) => args.run().await,
            WitCommands::Fetch(args) => args.run().await,
            WitCommands::Update(args) => args.run().await,
        }
    }
}

/// Build a WIT package from a directory. By default, this will fetch all dependencies needed
/// and encode them in the WIT package. This will generate a lock file that can be used to fetch
/// the dependencies in the future.
#[derive(Debug, Args)]
pub struct BuildArgs {
    /// The directory containing the WIT files to build.
    #[clap(short = 'd', long = "wit-dir", default_value = "wit")]
    pub dir: PathBuf,

    /// The name of the file that should be written. This can also be a full path. Defaults to the
    /// current directory with the name of the package.
    #[clap(short = 'o', long = "output")]
    pub output: Option<PathBuf>,

    #[clap(flatten)]
    pub common: Common,
}

/// Fetch dependencies for a component. This will read the package containing the world(s) you
/// have defined in the given wit directory (`wit` by default). It will then fetch the
/// dependencies and write them to the `deps` directory along with a lock file. If no lock file
/// exists, it will fetch all dependencies. If a lock file exists, it will fetch any
/// dependencies that are not in the lock file and update the lock file. To update the lock
/// file, use the `update` command.
#[derive(Debug, Args)]
pub struct FetchArgs {
    /// The directory containing the WIT files to fetch dependencies for.
    /// Falls back to workspace manifest if empty.
    pub dir: Option<PathBuf>,

    /// The desired output type of the dependencies. Valid options are "wit" or "wasm" (wasm is the
    /// WIT package binary format).
    #[clap(short = 't', long = "type")]
    pub output_type: Option<OutputType>,

    #[clap(flatten)]
    pub common: Common,
}

/// Update dependencies to the latest versions allowed by the WIT files and `wkg.toml`. This
/// behaves like `fetch`, except that it ignores the versions already pinned in `wkg.lock`: the
/// `deps` directory is re-populated and the lock file rewritten with whatever it resolves to.
#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// The directory containing the WIT files to update dependencies for.
    /// Falls back to workspace manifest if empty.
    #[clap(short = 'd', long = "wit-dir")]
    pub dir: Option<PathBuf>,

    /// The desired output type of the dependencies. Valid options are "wit" or "wasm" (wasm is the
    /// WIT package binary format).
    #[clap(short = 't', long = "type")]
    pub output_type: Option<OutputType>,

    #[clap(flatten)]
    pub common: Common,
}

impl BuildArgs {
    pub async fn run(self) -> anyhow::Result<()> {
        let client = self.common.get_client().await?;
        let mut lock_file = LockFile::load(false).await?;
        let (pkg_ref, version, bytes) = build_wit_dir(&self.dir, client, &mut lock_file).await?;
        let output_path = if let Some(path) = self.output {
            path
        } else {
            let mut file_name = pkg_ref.to_string();
            if let Some(version) = version {
                file_name.push_str(&format!("@{version}"));
            }
            file_name.push_str(".wasm");
            PathBuf::from(file_name)
        };

        tokio::fs::write(&output_path, bytes).await?;
        // Now write out the lock file since everything else succeeded
        lock_file.write().await?;
        eprintln!("WIT package written to {}", output_path.display());
        Ok(())
    }
}

/// Build a WIT package from a directory, returning the resolved package ref, optional
/// version, and the encoded component bytes.
pub async fn build_wit_dir(
    dir: impl AsRef<Path>,
    client: CachingClient<FileCache>,
    lock_file: &mut LockFile,
) -> anyhow::Result<(PackageRef, Option<Version>, Vec<u8>)> {
    check_dir(&dir).await?;
    let manifest = Manifest::load().await?;
    let result = wit::build_package(&manifest, dir.as_ref(), lock_file, client)
        .await
        .with_context(|| format!("failed to build WIT directory `{}`", dir.as_ref().display()))?;
    Ok(result)
}

pub async fn temp_wit_file(package: &PackageRef, bytes: &[u8]) -> anyhow::Result<NamedTempFile> {
    // Sanitize the package ref for use as a filename prefix: `namespace:name`
    // contains characters (`:`, `/`) that are invalid in filenames on some
    // platforms (notably Windows).
    let prefix: String = package.to_string().replace([':', '/'], "_");
    let tmp_handle = tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(".wasm")
        .tempfile()
        .context("Failed to create temporary file for built WIT package")
        .with_context(|| format!("package: {package}"))?;
    tokio::fs::write(tmp_handle.path(), &bytes)
        .await
        .context("Failed to write built WIT package to temp file")
        .with_context(|| format!("package: {package}"))?;

    tracing::debug!(tmp_pkg_path = %tmp_handle.path().display(), "Wrote temporary WIT package file");
    Ok(tmp_handle)
}

/// Whether the pins already in `wkg.lock` constrain resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolveMode {
    /// Honour the versions already pinned in the lock file (`wkg fetch`).
    Locked,
    /// Ignore existing pins and take the latest release matching each requirement
    /// (`wkg update`).
    Latest,
}

/// Which directories to operate on, and which manifest and lock file apply to them.
///
/// `wkg fetch` and `wkg update` do the same discovery, so they share this.
struct WorkspaceContext {
    cwd: PathBuf,
    /// `Some` when the invocation is rooted at a workspace root manifest.
    root: Option<WorkspaceRootConfig>,
    manifest_path: Option<PathBuf>,
    dirs: Vec<PathBuf>,
    manifest: Manifest,
}

impl WorkspaceContext {
    /// Discover the workspace root (if any) and the WIT directories to operate on. An explicit
    /// `dir` always wins; otherwise the workspace members are used, falling back to `wit`.
    async fn load(dir: Option<PathBuf>) -> anyhow::Result<Self> {
        let cwd = std::env::current_dir()?;
        let mut root = Manifest::load_root_workspace(&cwd)?;
        let manifest_path = find_root_manifest_for_wd(&cwd);
        // A member manifest takes precedence over the workspace root it belongs to, so running
        // from inside a member operates on that member alone.
        if root.as_ref().is_some_and(|root| {
            manifest_path
                .as_deref()
                .and_then(Path::parent)
                .is_some_and(|manifest_dir| manifest_dir != root.root_dir())
        }) {
            root = None;
        }

        let dirs = if let Some(dir) = dir {
            vec![dir]
        } else {
            root.as_ref()
                .map(|r| r.members.clone())
                .unwrap_or_else(|| vec![PathBuf::from("wit")])
        };
        let manifest = match root.as_ref() {
            Some(root) => {
                let manifest_path = root.root_dir().join(MANIFEST_FILE_NAME);
                Manifest::load_from_path(manifest_path)?
            }
            None => match manifest_path.as_ref() {
                Some(path) => Manifest::load_from_path(path)?,
                None => Manifest::default(),
            },
        };

        for dir in &dirs {
            check_dir(dir).await?;
        }

        Ok(Self {
            cwd,
            root,
            manifest_path,
            dirs,
            manifest,
        })
    }

    /// Resolve dependencies and write them out, routing through the workspace-aware path when
    /// the invocation is rooted at a workspace root.
    async fn run(
        &self,
        common: &Common,
        output: OutputType,
        mode: ResolveMode,
    ) -> anyhow::Result<()> {
        match self.root.as_ref() {
            Some(root) => self.run_workspace(common, output, mode, root).await,
            None => {
                let lock_dir = self
                    .manifest_path
                    .as_deref()
                    .and_then(Path::parent)
                    .unwrap_or(&self.cwd);
                self.run_dirs(common, output, mode, lock_dir.join(LOCK_FILE_NAME))
                    .await
            }
        }
    }

    /// Resolve dependencies for a workspace root, merging the dependency trees of every member
    /// into `<root-dir>/wkg/deps` and a single root lock file.
    async fn run_workspace(
        &self,
        common: &Common,
        output: OutputType,
        mode: ResolveMode,
        root: &WorkspaceRootConfig,
    ) -> anyhow::Result<()> {
        // Load/create the root lock file. This is the file that will be committed back to disk
        let lock_path = root.root_dir().join(LOCK_FILE_NAME);
        let mut lock_file = load_or_create_lock(&lock_path).await?;

        // Drop existing pins before the verifier builds the members, so that member builds and
        // the merged resolution below agree on the same freshly resolved versions.
        if mode == ResolveMode::Latest {
            lock_file.packages.clear();
        }

        let verifier = PublishVerifier::try_new(
            root.members.as_ref(),
            "tmp_local_fetch",
            common.load_config().await?,
            common.load_cache().await?,
            &mut lock_file,
            false,
        )
        .await?;

        // Resolve dependencies for every requested member through the publish verifier
        let mut merged = DependencyResolutionMap::default();
        for dir in &self.dirs {
            let resolved = wit::resolve_dependencies(
                &self.manifest,
                dir,
                Some(&lock_file),
                verifier.client.clone(),
            )
            .await
            .with_context(|| format!("failed to resolve dependencies for {}", dir.display()))?;
            for (pkg, resolution) in resolved.as_ref() {
                if verifier.packages.contains(pkg) {
                    continue;
                }
                merged.insert(pkg.clone(), resolution.clone());
            }
        }

        lock_file.update_dependencies(&merged);

        // Ensure `<root-dir>/wkg/` exists and drop the aggregated deps into `<root-dir>/wkg/deps`.
        // `populate_dependencies` canonicalizes its argument, so the parent must exist.
        let out_dir = root.out_dir();
        tokio::fs::create_dir_all(&out_dir)
            .await
            .with_context(|| format!("failed to create {}", out_dir.display()))?;
        wit::populate_dependencies_workspace(&out_dir, &merged, output)
            .await
            .with_context(|| {
                format!(
                    "failed to populate workspace deps at {}",
                    out_dir.join(WIT_DEPS_DIR).display(),
                )
            })?;

        // Only commit the lock once the deps were written successfully
        lock_file
            .write()
            .await
            .with_context(|| format!("failed to commit lock file at {}", lock_path.display()))
    }

    /// Iterate the directories and run [`wit::fetch_dependencies`], unioning each call's resolved
    /// lock entries into a single set.
    /// `fetch_dependencies` replaces [`LockFile`] packages on every call so we snapshot
    /// between calls to avoid losing earlier entries.
    async fn run_dirs(
        &self,
        common: &Common,
        output: OutputType,
        mode: ResolveMode,
        lock_path: PathBuf,
    ) -> anyhow::Result<()> {
        let client = common.get_client().await?;
        let mut lock_file = load_or_create_lock(&lock_path).await?;

        // Dropping the pins makes the resolver pick the latest release matching each
        // requirement instead of reusing what the lock file already recorded.
        if mode == ResolveMode::Latest {
            lock_file.packages.clear();
        }

        let mut union: BTreeSet<LockedPackage> = BTreeSet::new();
        merge_locked_packages(&mut union, std::mem::take(&mut lock_file.packages));
        for dir in &self.dirs {
            wit::fetch_dependencies(&self.manifest, dir, &mut lock_file, client.clone(), output)
                .await
                .with_context(|| format!("failed to fetch dependencies for {}", dir.display()))?;
            merge_locked_packages(&mut union, std::mem::take(&mut lock_file.packages));
        }
        lock_file.packages = union;

        lock_file.write().await?;
        Ok(())
    }
}

impl FetchArgs {
    pub async fn run(self) -> anyhow::Result<()> {
        let ctx = WorkspaceContext::load(self.dir.clone()).await?;
        ctx.run(
            &self.common,
            self.output_type.unwrap_or_default(),
            ResolveMode::Locked,
        )
        .await
    }
}

/// Open `<root-dir>/wkg.lock` for read-write, creating it as an empty lockfile if missing.
/// Mirrors `LockFile::load`'s create-if-absent semantics but at an explicit path.
async fn load_or_create_lock(path: &Path) -> anyhow::Result<LockFile> {
    if !tokio::fs::try_exists(path).await? {
        let mut empty = LockFile::new_with_path([], path).await?;
        empty.write().await?;
        drop(empty);
    }
    LockFile::load_from_path(path, false)
        .await
        .with_context(|| format!("failed to load lock file at {}", path.display()))
}

/// Merge `incoming` locked packages into `acc`, unioning per-package version
/// entries when the same `(name, registry)` key appears in both sets. Newer
/// version entries win on conflicting requirements within a package.
fn merge_locked_packages(acc: &mut BTreeSet<LockedPackage>, incoming: BTreeSet<LockedPackage>) {
    for pkg in incoming {
        if let Some(existing) = acc.take(&pkg) {
            let mut merged = existing;
            for v in pkg.versions {
                if let Some(slot) = merged
                    .versions
                    .iter_mut()
                    .find(|e| e.requirement == v.requirement)
                {
                    *slot = v;
                } else {
                    merged.versions.push(v);
                }
            }
            acc.insert(merged);
        } else {
            acc.insert(pkg);
        }
    }
}

impl UpdateArgs {
    pub async fn run(self) -> anyhow::Result<()> {
        let ctx = WorkspaceContext::load(self.dir.clone()).await?;
        ctx.run(
            &self.common,
            self.output_type.unwrap_or_default(),
            ResolveMode::Latest,
        )
        .await
    }
}

async fn check_dir(dir: impl AsRef<Path>) -> anyhow::Result<()> {
    let dir = dir.as_ref();
    tokio::fs::metadata(dir).await
        .with_context(|| format!("unable to read wit directory: {}", dir.display()))
        .context("This command should be run from the parent directory of the wit directory or a directory can be overridden with the --wit-dir argument")
        .map(|_|())
}
