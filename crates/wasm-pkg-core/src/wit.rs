//! Functions for building WIT packages and fetching their dependencies.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::{Context as _, Result, bail};
use indexmap::IndexMap;
use petgraph::{Direction, data::Build};
use semver::{Version, VersionReq};
use tokio::io::AsyncReadExt as _;
use wasm_metadata::{AddMetadata, AddMetadataField};
use wasm_pkg_client::{
    PackageRef,
    caching::{CachingClient, FileCache},
};
use wasm_pkg_common::package::PackageSpec;
use wit_component::WitPrinter;
use wit_parser::{PackageId, PackageName, Resolve};

use crate::{
    lock::LockFile,
    manifest::Manifest,
    resolver::{
        DecodedDependency, Dependency, DependencyGraph, DependencyResolution,
        DependencyResolutionMap, DependencyResolver, LocalPackageIndex, LocalResolution,
        RegistryPackage,
    },
};

/// Directory holding WIT dependencies for one or more packages
pub const WIT_DEPS_DIR: &str = "deps";

/// The supported output types for WIT deps
#[derive(Debug, Clone, Copy, Default)]
pub enum OutputType {
    /// Output each dependency as a WIT file in the deps directory.
    #[default]
    Wit,
    /// Output each dependency as a wasm binary file in the deps directory.
    Wasm,
}

impl FromStr for OutputType {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let lower_trim = s.trim().to_lowercase();
        match lower_trim.as_str() {
            "wit" => Ok(Self::Wit),
            "wasm" => Ok(Self::Wasm),
            _ => Err(anyhow::anyhow!("Invalid output type: {s}")),
        }
    }
}

/// Builds a WIT package given the manifest and directory to parse. Will update the given lock
/// file with the resolved dependencies but will not write it to disk.
pub async fn build_package(
    manifest: &Manifest,
    wit_dir: impl AsRef<Path>,
    lock_file: &mut LockFile,
    client: CachingClient<FileCache>,
) -> Result<(PackageRef, Option<Version>, Vec<u8>)> {
    let dependencies = resolve_dependencies(manifest, &wit_dir, Some(lock_file), client)
        .await
        .context("Unable to resolve dependencies")?;

    lock_file.update_dependencies(&dependencies);

    let (resolve, pkg_id) = dependencies
        .generate_resolve(wit_dir.as_ref())
        .await
        .map_err(|e| {
            if manifest.has_override(wit_dir.as_ref()) {
                e.context("hint: override present for WIT directory".to_string())
            } else {
                e
            }
        })?;
    let bytes = wit_component::encode(&resolve, pkg_id, false)?;

    let pkg = &resolve.packages[pkg_id];
    let name = PackageRef::new(
        pkg.name
            .namespace
            .parse()
            .context("Invalid namespace found in package")?,
        pkg.name
            .name
            .parse()
            .context("Invalid name found in package")?,
    );
    let version = pkg
        .name
        .version
        .as_ref()
        .map(|v| v.to_string().parse())
        .transpose()
        .context("Invalid version found in package")?;

    let processed_by_version = option_env!("WIT_VERSION_INFO").unwrap_or(env!("CARGO_PKG_VERSION"));

    let metadata = manifest.metadata.clone().unwrap_or_default();
    let add_metadata = {
        /// MetadataField::Set iff the given Option is Some
        fn set<T: std::fmt::Debug + Clone>(opt: Option<T>) -> AddMetadataField<T> {
            opt.map(AddMetadataField::Set).unwrap_or_default()
        }
        let mut add = AddMetadata::default();
        add.name = set(Some(format!("{}:{}", pkg.name.namespace, pkg.name.name)));
        add.processed_by = vec![(
            env!("CARGO_PKG_NAME").to_string(),
            processed_by_version.to_string(),
        )];
        add.authors = set(metadata.authors.map(|v| v.parse()).transpose()?);
        add.description = set(metadata.description.map(|v| v.parse()).transpose()?);
        add.licenses = set(metadata.licenses.map(|v| v.parse()).transpose()?);
        add.source = set(metadata.source.map(|v| v.parse()).transpose()?);
        add.homepage = set(metadata.homepage.map(|v| v.parse()).transpose()?);
        add.revision = set(metadata.revision.map(|v| v.parse()).transpose()?);
        add.version = set(version);
        add
    };
    let bytes = add_metadata.to_wasm(&bytes)?;

    Ok((name, pkg.name.version.clone(), bytes))
}

/// Fetches and optionally updates all dependencies for the given path and writes them in the
/// specified format. The lock file will be updated with the resolved dependencies but will not be
/// written to disk.
///
/// This is mostly a convenience wrapper around [`resolve_dependencies`] and [`populate_dependencies`].
pub async fn fetch_dependencies(
    manifest: &Manifest,
    wit_dir: impl AsRef<Path>,
    lock_file: &mut LockFile,
    client: CachingClient<FileCache>,
    output: OutputType,
) -> Result<()> {
    // Don't pass lock file if update is true
    let dependencies = resolve_dependencies(manifest, &wit_dir, Some(lock_file), client).await?;
    lock_file.update_dependencies(&dependencies);
    populate_dependencies(wit_dir, &dependencies, output).await
}

/// Generate the list of all packages and their version requirement from the given path (a directory
/// or file).
///
/// This is a lower level function exposed for convenience that is used by higher level functions
/// for resolving dependencies.
pub fn get_packages(
    path: impl AsRef<Path>,
) -> Result<(PackageSpec, HashSet<(PackageRef, VersionReq)>)> {
    let path = path.as_ref();

    // Build a package group out of a single file or a directory
    let group = match std::fs::metadata(path).map(|m| m.file_type()) {
        Ok(ftype) => {
            if ftype.is_file() {
                let contents = std::fs::read_to_string(path)
                    .with_context(|| format!("Couldn't read WIT file @ [{}]", path.display()))?;
                wit_parser::UnresolvedPackageGroup::parse(path, &contents)
                    .map_err(|(src_map, err)| {
                        anyhow::format_err!(
                            "failed to parse WIT file @ [{}]: {}",
                            path.display(),
                            err.render(&src_map)
                        )
                    })
                    .context("Couldn't parse package")?
            } else if ftype.is_dir() {
                wit_parser::UnresolvedPackageGroup::parse_dir(path)
                    .context("Couldn't parse package")?
            } else {
                anyhow::bail!("unsupported file type for package group, must be file or directory")
            }
        }
        Err(_) => bail!("failed to check metadata for path [{}]", path.display()),
    };

    let package = PackageRef::new(
        group
            .main
            .name
            .namespace
            .parse()
            .context("Invalid namespace found in package")?,
        group
            .main
            .name
            .name
            .parse()
            .context("Invalid name found in package")?,
    );
    let package = PackageSpec {
        package,
        version: group.main.name.version.clone(),
    };

    let defined = defined_packages(&group);

    // Get all package refs from the main package and then from any nested packages, leaving out
    // the packages the group defines itself
    let packages: HashSet<(PackageRef, VersionReq)> = packages_from_foreign_deps(
        group
            .main
            .foreign_deps
            .into_keys()
            .chain(
                group
                    .nested
                    .into_iter()
                    .flat_map(|pkg| pkg.foreign_deps.into_keys()),
            )
            .filter(|dep| !defined.contains(dep)),
    )
    .collect();

    Ok((package, packages))
}

/// The main and nested packages a group defines.
fn defined_packages(group: &wit_parser::UnresolvedPackageGroup) -> HashSet<PackageName> {
    std::iter::once(group.main.name.clone())
        .chain(group.nested.iter().map(|pkg| pkg.name.clone()))
        .collect()
}

/// Build an acyclic [`DependencyGraph`] for the provided WIT package paths alongside a [`LocalPackageIndex`].
///
/// # Errors
///
/// The function will return an error if there are duplicate references to the same package or if
/// there are cyclical dependencies between packages.
pub(crate) fn get_local_dependencies(
    paths: &[impl AsRef<Path>],
) -> Result<(DependencyGraph<PackageSpec>, LocalPackageIndex)> {
    let pkg_trees = paths
        .iter()
        .map(|path| get_packages(path).map(|(pkg, deps)| ((pkg, path), deps)))
        .collect::<Result<Vec<_>, _>>()?;
    let mut graph = DependencyGraph::new();
    let mut indices = HashMap::new();
    // establish all nodes
    for ((spec, path), _) in &pkg_trees {
        let id = graph.add_node(spec.clone());
        if indices
            .insert(spec.package.clone(), (id, path.as_ref().to_owned()))
            .is_some()
        {
            anyhow::bail!("duplicate references to package detected: {spec}");
        }
    }
    for ((spec, _), deps) in pkg_trees {
        // TODO handle version matching for dependencies
        for (dep, _version) in deps {
            if let Some(&(dep, _)) = indices.get(&dep) {
                let pkg = &spec.package;
                let (id, _) = indices[pkg];
                // // pkg <=DependsOn= dep
                graph
                    .try_update_edge(id, dep, Direction::Incoming)
                    .map_err(|e| {
                        match e {
                            petgraph::acyclic::AcyclicEdgeError::Cycle(cycle) => {
                                anyhow::anyhow!("cyclical dependency detected")
                                    .context(format!("other package: {}", graph[cycle.node_id()]))
                            }
                            petgraph::acyclic::AcyclicEdgeError::SelfLoop => {
                                anyhow::anyhow!("Package is declaring self as a dependency.")
                            }
                            petgraph::acyclic::AcyclicEdgeError::InvalidEdge => anyhow::anyhow!(
                                "Could not successfully add the edge to the underlying graph."
                            ),
                        }
                        .context(format!("package: {pkg}"))
                    })?;
            }
        }
    }
    Ok((graph, indices))
}

/// Builds a list of resolved dependencies loaded from the component or path containing the WIT.
/// This will configure the resolver, override any dependencies from manifest and resolve the
/// dependency map. This map can then be used in various other functions for fetching the
/// dependencies and/or building a final resolved package.
pub async fn resolve_dependencies(
    manifest: &Manifest,
    path: impl AsRef<Path>,
    lock_file: Option<&LockFile>,
    client: CachingClient<FileCache>,
) -> Result<DependencyResolutionMap> {
    let mut resolver = DependencyResolver::new_with_client(client, lock_file)?;
    // add deps from manifest first in case they're local deps and then add deps from the directory
    if let Some(overrides) = manifest.overrides.as_ref() {
        tracing::debug!("detected manifest overrides");
        for (pkg, ovr) in overrides.iter() {
            let pkg: PackageRef = pkg.parse().context("Unable to parse as a package ref")?;
            let dep = match (ovr.path.as_ref(), ovr.version.as_ref()) {
                (Some(path), v) => {
                    if v.is_some() {
                        tracing::warn!("Ignoring version override for local package");
                    }
                    let path = tokio::fs::canonicalize(path).await.with_context(|| {
                        format!("resolving local dependency {}", path.display())
                    })?;
                    Dependency::Local(path)
                }
                (None, Some(version)) => Dependency::Package(RegistryPackage {
                    name: Some(pkg.clone()),
                    version: version.to_owned(),
                    registry: None,
                }),
                (None, None) => {
                    tracing::warn!("Found override without version or path, ignoring");
                    continue;
                }
            };

            tracing::debug!(dependency = %dep);
            resolver
                .add_dependency(&pkg, &dep)
                .await
                .with_context(|| format!("unable to add dependency {dep}"))?;
        }
    }
    let (_spec, packages) = get_packages(path)?;
    resolver.add_packages(packages).await?;
    resolver.resolve().await
}

/// Populate a list of dependencies into the given directory. If the directory does not exist it
/// will be created. Any existing files in the directory will be deleted. The dependencies will be
/// put into the `deps` subdirectory within the directory in the format specified by the output
/// type. Please note that if a local dep is encountered when using [`OutputType::Wasm`] and it
/// isn't a wasm binary, it will be copied directly to the directory and not packaged into a WIT
/// package first
pub async fn populate_dependencies(
    path: impl AsRef<Path>,
    deps: &DependencyResolutionMap,
    output: OutputType,
) -> Result<()> {
    let path = path.as_ref();

    // Resolve, decode and fetch everything *before* touching the existing deps directory.
    // `prepare_deps_dir` deletes that directory outright, so any fallible work left until
    // after it would leave the caller with no dependencies at all when it fails. Staging the
    // work while the old `deps` is still on disk is safe because
    // `UnresolvedPackageGroup::parse_dir` only reads `*.wit` files at the top level of `path`
    // and skips subdirectories.

    // For wit output, generate the resolve and then output each package in the resolve that the
    // root does not define itself
    if let OutputType::Wit = output {
        let (resolve, pkg_id) = deps.generate_resolve(path).await?;
        let root = wit_parser::UnresolvedPackageGroup::parse_dir(path)
            .context("Couldn't parse package")?;
        let deps_path = prepare_deps_dir(path).await?;
        return print_wit_from_resolve(&resolve, pkg_id, &defined_packages(&root), &deps_path)
            .await;
    }

    let decoded = deps.decode_dependencies().await?;
    let fetched = fetch_wasm_deps(&decoded).await?;
    let deps_path = prepare_deps_dir(path).await?;
    write_wasm_deps(&deps_path, &decoded, &fetched).await
}

async fn prepare_deps_dir(path: &Path) -> Result<PathBuf> {
    // Canonicalizing will error if the path doesn't exist, so we don't need to check for that
    let path = tokio::fs::canonicalize(path).await?;
    if !tokio::fs::metadata(&path).await?.is_dir() {
        anyhow::bail!("Path is not a directory");
    }
    let deps_path = path.join(WIT_DEPS_DIR);
    // Remove the whole directory if it already exists and then recreate
    if let Err(e) = tokio::fs::remove_dir_all(&deps_path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(anyhow::anyhow!("Unable to remove deps directory: {e}")
            .context(format!("dir: {}", deps_path.display())));
    }
    tokio::fs::create_dir_all(&deps_path).await?;
    Ok(deps_path)
}

/// Read and encode the contents of every [`OutputType::Wasm`] dependency into memory.
///
/// This performs all of the fallible work of writing wasm deps (registry fetches, decoding and
/// re-encoding) so that it happens *before* [`prepare_deps_dir`] clears the existing deps
/// directory. A failure here therefore leaves the dependencies already on disk untouched.
async fn fetch_wasm_deps(
    decoded_deps: &IndexMap<PackageName, DecodedDependency<'_>>,
) -> Result<HashMap<PackageName, Vec<u8>>> {
    let mut fetched = HashMap::with_capacity(decoded_deps.len());
    for (name, dep) in decoded_deps.iter() {
        match dep {
            DecodedDependency::Wit {
                resolution: DependencyResolution::Local(_),
                ..
            } => {}
            // This case shouldn't happen because registries only support wit packages. We can't get
            // a resolve from the unresolved group, so error out here. Ideally we could print the
            // unresolved group, but WitPrinter doesn't support that yet
            DecodedDependency::Wit {
                resolution: DependencyResolution::Registry(_),
                ..
            } => {
                anyhow::bail!("Unable to resolve dependency, this is a programmer error");
            }
            // Right now WIT packages include all of their dependencies, so we don't need to fetch
            // those too. In the future, we'll need to look for unsatisfied dependencies and fetch
            // them
            DecodedDependency::Wasm {
                resolution,
                decoded,
            } => {
                let bytes = match resolution {
                    DependencyResolution::Local(local) => {
                        let meta = tokio::fs::metadata(&local.path).await?;
                        if !meta.is_file() {
                            anyhow::bail!("Local dependency is not single wit package file");
                        }
                        tokio::fs::read(&local.path)
                            .await
                            .context("Unable to read local dependency")?
                    }
                    DependencyResolution::Registry(registry) => {
                        let mut reader = registry.fetch().await?;
                        let mut bytes = Vec::new();
                        reader.read_to_end(&mut bytes).await?;
                        bytes
                    }
                };
                // Write a compiled component as the package it exports
                let bytes = match wit_component::decode(&bytes)
                    .with_context(|| format!("failed to decode dependency `{name}`"))?
                {
                    wit_component::DecodedWasm::Component(..) => {
                        wit_component::encode(decoded.resolve(), decoded.package(), false)
                            .with_context(|| format!("failed to encode dependency `{name}`"))?
                    }
                    wit_component::DecodedWasm::WitPackage(..) => bytes,
                };
                fetched.insert(name.clone(), bytes);
            }
        }
    }
    Ok(fetched)
}

async fn write_wasm_deps(
    deps_path: &Path,
    decoded_deps: &IndexMap<PackageName, DecodedDependency<'_>>,
    fetched: &HashMap<PackageName, Vec<u8>>,
) -> Result<()> {
    for (name, dep) in decoded_deps.iter() {
        let mut output_path = deps_path.join(name_from_package_name(name));

        match dep {
            DecodedDependency::Wit {
                resolution: DependencyResolution::Local(local),
                ..
            } => {
                // Local deps always need to be written to a subdirectory of deps so create that here
                tokio::fs::create_dir_all(&output_path).await?;
                write_local_dep(local, output_path).await?;
            }
            DecodedDependency::Wit {
                resolution: DependencyResolution::Registry(_),
                ..
            } => {
                // Already rejected while staging in `fetch_wasm_deps`
                anyhow::bail!("Unable to resolve dependency, this is a programmer error");
            }
            DecodedDependency::Wasm { .. } => {
                // This is going to be written to a single file, so we don't create a directory here
                // NOTE(thomastaylor312): This janky looking thing is to avoid chopping off the
                // patch number from the release. Once `add_extension` is stabilized, we can use
                // that instead
                let mut file_name = output_path.file_name().unwrap().to_owned();
                file_name.push(".wasm");
                output_path.set_file_name(file_name);
                let bytes = fetched
                    .get(name)
                    .with_context(|| format!("missing staged content for dependency `{name}`"))?;
                tokio::fs::write(output_path, bytes)
                    .await
                    .context("Unable to write dependency")?;
            }
        }
    }
    Ok(())
}

fn packages_from_foreign_deps(
    deps: impl IntoIterator<Item = PackageName>,
) -> impl Iterator<Item = (PackageRef, VersionReq)> {
    deps.into_iter().filter_map(|dep| {
        let name = PackageRef::new(dep.namespace.parse().ok()?, dep.name.parse().ok()?);
        let version = match dep.version {
            Some(v) => format!("={v}"),
            None => "*".to_string(),
        };
        Some((
            name,
            version
                .parse()
                .expect("Unable to parse into version request, this is programmer error"),
        ))
    })
}

async fn write_local_dep(local: &LocalResolution, output_path: impl AsRef<Path>) -> Result<()> {
    let meta = tokio::fs::metadata(&local.path).await?;
    if meta.is_file() {
        tokio::fs::copy(
            &local.path,
            output_path.as_ref().join(local.path.file_name().unwrap()),
        )
        .await?;
    } else {
        // For now, don't try to recurse, since most of the tools don't recurse unless
        // there is a deps folder anyway, which we don't care about here
        let mut dir = tokio::fs::read_dir(&local.path).await?;
        while let Some(entry) = dir.next_entry().await? {
            if !entry.metadata().await?.is_file() {
                continue;
            }
            let entry_path = entry.path();
            tokio::fs::copy(
                &entry_path,
                output_path.as_ref().join(entry_path.file_name().unwrap()),
            )
            .await?;
        }
    }
    Ok(())
}

async fn print_wit_from_resolve(
    resolve: &Resolve,
    top_level_id: PackageId,
    defined: &HashSet<PackageName>,
    root_deps_dir: &Path,
) -> Result<()> {
    print_wit_packages(
        resolve,
        root_deps_dir,
        resolve
            .packages
            .iter()
            .filter(|(id, pkg)| *id != top_level_id && !defined.contains(&pkg.name)),
    )
    .await
}

async fn print_wit_packages<'a>(
    resolve: &Resolve,
    root_deps_dir: &Path,
    packages: impl IntoIterator<Item = (PackageId, &'a wit_parser::Package)>,
) -> Result<()> {
    for (id, pkg) in packages {
        let dep_path = root_deps_dir.join(name_from_package_name(&pkg.name));
        tokio::fs::create_dir_all(&dep_path).await?;
        let mut printer = WitPrinter::default();
        printer
            .print(resolve, id, &[])
            .context("Unable to print wit")?;
        tokio::fs::write(dep_path.join("package.wit"), &printer.output.to_string()).await?;
    }
    Ok(())
}

/// Populate dependency list to a given directory, aggregating subdirectory dependencies.
/// Behaves like [`populate_dependencies`], but is intended for workspace-scoped aggregation
///
/// [`OutputType::Wit`] will merge all decoded dependencies into a single [`Resolve`], printing
/// each package.
/// [`OutputType::Wasm`] behaves identically to [`populate_dependencies`].
pub async fn populate_dependencies_workspace(
    path: impl AsRef<Path>,
    deps: &DependencyResolutionMap,
    output: OutputType,
) -> Result<()> {
    let path = path.as_ref();
    // As in `populate_dependencies`, decode and merge before clearing the deps directory so a
    // failure leaves the existing dependencies in place.
    let deps = deps.decode_dependencies().await?;

    if let OutputType::Wit = output {
        let mut merged = Resolve {
            all_features: true,
            ..Resolve::default()
        };
        for decoded in deps.into_values() {
            match decoded {
                DecodedDependency::Wit {
                    resolution,
                    package,
                } => {
                    let name = resolution.name().to_string();
                    merged
                        .push_group(package)
                        .with_context(|| format!("failed to merge `{name}`"))?;
                }
                DecodedDependency::Wasm {
                    resolution,
                    decoded,
                } => {
                    let name = resolution.name().to_string();
                    let resolve = match decoded {
                        wit_component::DecodedWasm::WitPackage(resolve, _) => resolve,
                        wit_component::DecodedWasm::Component(resolve, _) => resolve,
                    };
                    merged
                        .merge(resolve)
                        .with_context(|| format!("failed to merge world for `{name}`"))?;
                }
            }
        }
        let deps_path = prepare_deps_dir(path).await?;
        return print_wit_packages(&merged, &deps_path, merged.packages.iter()).await;
    }

    let fetched = fetch_wasm_deps(&deps).await?;
    let deps_path = prepare_deps_dir(path).await?;
    write_wasm_deps(&deps_path, &deps, &fetched).await
}

/// Given a package name, returns a valid directory/file name for it (thanks windows!)
fn name_from_package_name(package_name: &PackageName) -> String {
    let package_name_str = package_name.to_string();
    package_name_str.replace([':', '@'], "-")
}
