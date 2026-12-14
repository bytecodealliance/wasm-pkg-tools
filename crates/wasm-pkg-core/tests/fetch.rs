use std::{collections::HashMap, path::Path};

use rstest::rstest;
use sha2::{Digest, Sha256};
use tokio::process::Command;
use wasm_pkg_client::{
    Client, Config,
    caching::{CachingClient, FileCache},
};
use wasm_pkg_core::{
    lock::LockFile,
    manifest::{Manifest, Override},
    wit::{self, OutputType},
};
use wit_component::{DecodedWasm, StringEncoding};
use wit_parser::{ManglingAndAbi, Resolve};

mod common;

#[rstest]
#[case("dog-fetcher", 1)]
#[case("cli-example", 2)]
#[tokio::test]
async fn test_fetch(
    #[case] fixture_name: &str,
    #[case] expected_deps: usize,
    #[values(OutputType::Wasm, OutputType::Wit)] output: OutputType,
) {
    let (_temp, fixture_path) = common::load_fixture(fixture_name).await.unwrap();
    let lock_file = fixture_path.join("wkg.lock");
    let mut lock = LockFile::new_with_path([], &lock_file)
        .await
        .expect("Should be able to create a new lock file");
    let (_temp_cache, client) = common::get_client().await.unwrap();

    wit::fetch_dependencies(
        &Manifest::default(),
        fixture_path.join("wit"),
        &mut lock,
        client,
        output,
    )
    .await
    .expect("Should be able to fetch the dependencies");

    assert_eq!(
        lock.packages.len(),
        expected_deps,
        "Should have the correct number of packages in the lock file"
    );

    // Now try to build the component to make sure the deps work
    build_component(&fixture_path).await;
}

#[rstest]
#[tokio::test]
async fn test_nested_local(#[values(OutputType::Wasm, OutputType::Wit)] output: OutputType) {
    let (_temp, fixture_path) = common::load_fixture("nested-local").await.unwrap();
    let project_path = fixture_path.join("project");
    let lock_file = project_path.join("wkg.lock");
    let mut lock = LockFile::new_with_path([], &lock_file)
        .await
        .expect("Should be able to create a new lock file");
    let mut manifest = Manifest::default();
    let overrides = manifest.overrides.get_or_insert(HashMap::default());
    overrides.insert(
        "my:local".to_string(),
        Override {
            path: Some(fixture_path.join("local-dep/wit")),
            ..Default::default()
        },
    );
    let (_temp_cache, client) = common::get_client().await.unwrap();

    wit::fetch_dependencies(
        &manifest,
        project_path.join("wit"),
        &mut lock,
        client,
        output,
    )
    .await
    .expect("Should be able to fetch the dependencies");

    assert_eq!(
        lock.packages.len(),
        1,
        "Should have the correct number of packages in the lock file"
    );
}

#[rstest]
#[tokio::test]
async fn test_transitive_local(#[values(OutputType::Wasm, OutputType::Wit)] output: OutputType) {
    let (_temp, fixture_path) = common::load_fixture("transitive-local").await.unwrap();
    let project_path = fixture_path.join("example-a");
    let lock_file = project_path.join("wkg.lock");
    let mut lock = LockFile::new_with_path([], &lock_file)
        .await
        .expect("Should be able to create a new lock file");
    // ```toml
    // [overrides]
    // "example-b:bar" = { "path" = "../example-b/wit" }
    // "example-c:baz" = { "path" = "../example-c/wit" }
    // "example-c:nested" = { "path" = "../example-c/wit/nested" }
    // ```
    let manifest = Manifest {
        overrides: Some(HashMap::from([
            (
                "example-b:bar".to_string(),
                Override {
                    path: Some(fixture_path.join("example-b/wit")),
                    version: None,
                },
            ),
            (
                "example-c:baz".to_string(),
                Override {
                    path: Some(fixture_path.join("example-c/wit")),
                    version: None,
                },
            ),
            (
                "example-c:nested".to_string(),
                Override {
                    path: Some(fixture_path.join("example-c/wit/nested")),
                    version: None,
                },
            ),
        ])),
        ..Default::default()
    };
    let (_temp_cache, client) = common::get_client().await.unwrap();

    // If overrides didn't properly resolve, this will fail
    wit::fetch_dependencies(
        &manifest,
        project_path.join("wit"),
        &mut lock,
        client,
        output,
    )
    .await
    .unwrap_or_else(|e| panic!("Should be able to fetch the dependencies: {e:#}"));

    // Ensure that the deps directory contains the correct dependencies
    let mut deps_dir = tokio::fs::read_dir(project_path.join("wit/deps"))
        .await
        .expect("Should be able to read the deps directory");
    let mut deps = Vec::new();
    while let Ok(Some(entry)) = deps_dir.next_entry().await {
        deps.push(entry.file_name().to_string_lossy().to_string());
    }
    assert_eq!(deps.len(), 3);
    assert!(deps.contains(&"example-b-bar-0.1.0".to_string()));
    assert!(deps.contains(&"example-c-baz-0.1.0".to_string()));
    assert!(deps.contains(&"example-c-nested-0.1.0".to_string()));

    // All dependencies are local, so the lock file should be empty
    assert_eq!(
        lock.packages.len(),
        0,
        "Should have the correct number of packages in the lock file"
    );
}

#[rstest]
#[tokio::test]
async fn test_inline_packages(#[values(OutputType::Wasm, OutputType::Wit)] output: OutputType) {
    let (_temp, fixture_path) = common::load_fixture("inline-packages").await.unwrap();
    let project_path = fixture_path.join("project");
    let lock_file = project_path.join("wkg.lock");
    let mut lock = LockFile::new_with_path([], &lock_file)
        .await
        .expect("Should be able to create a new lock file");
    let manifest = Manifest {
        overrides: Some(HashMap::from([(
            "example:dep".to_string(),
            Override {
                path: Some(fixture_path.join("local-dep/wit")),
                version: None,
            },
        )])),
        ..Default::default()
    };
    let (_temp_cache, client) = common::get_client().await.unwrap();

    // No registry is configured for `example`, so this fails if `example:inline`, which the root
    // package defines inline, is resolved as a dependency
    wit::fetch_dependencies(
        &manifest,
        project_path.join("wit"),
        &mut lock,
        client,
        output,
    )
    .await
    .unwrap_or_else(|e| panic!("Should be able to fetch the dependencies: {e:#}"));

    // The deps directory holds the dependency of the inline package, but not the inline package
    // itself, which would then be defined twice
    let mut deps_dir = tokio::fs::read_dir(project_path.join("wit/deps"))
        .await
        .expect("Should be able to read the deps directory");
    let mut deps = Vec::new();
    while let Ok(Some(entry)) = deps_dir.next_entry().await {
        deps.push(entry.file_name().to_string_lossy().to_string());
    }
    assert_eq!(deps, ["example-dep-0.1.0"]);

    // Now try to parse the package to make sure the deps work
    let mut resolve = Resolve::default();
    resolve
        .push_dir(project_path.join("wit"))
        .unwrap_or_else(|e| panic!("Should be able to parse the package with its deps: {e:#}"));

    // The only dependency is local, so the lock file should be empty
    assert_eq!(
        lock.packages.len(),
        0,
        "Should have the correct number of packages in the lock file"
    );
}

/// The WIT of two components, `example:a` and `example:b`. Each exports its own interface and imports
/// `example:shared/log`, so each carries its own (partial) copy of `example:shared`, as compiled
/// components carry the WASI packages they import.
const COMPONENT_A: &str = r#"
package example:a@0.1.0;

interface greet {
    use example:shared/types@0.1.0.{name};
    hello: func(n: name) -> string;
}

world a {
    import example:shared/log@0.1.0;
    export greet;
}

package example:shared@0.1.0 {
    interface types {
        type name = string;
    }

    interface log {
        log: func(msg: string);
    }
}
"#;

const COMPONENT_B: &str = r#"
package example:b@0.1.0;

interface count {
    use example:shared/types@0.1.0.{name};
    count: func(n: name) -> u32;
}

world b {
    import example:shared/log@0.1.0;
    export count;
}

package example:shared@0.1.0 {
    interface types {
        type name = string;
    }

    interface log {
        log: func(msg: string);
    }
}
"#;

/// Builds a component (not a WIT package) from the world in `wit`, as a compiler would, with a dummy core
/// module.
fn component(wit: &str) -> Vec<u8> {
    let mut resolve = Resolve::default();
    let pkg = resolve.push_source("component.wit", wit).unwrap();
    let world = resolve.select_world(&[pkg], None).unwrap();
    let mut module = wit_component::dummy_module(&resolve, world, ManglingAndAbi::Standard32);
    wit_component::embed_component_metadata(
        &mut module,
        &resolve,
        world,
        StringEncoding::UTF8,
        false,
    )
    .unwrap();
    let component = wit_component::ComponentEncoder::default()
        .module(&module)
        .unwrap()
        .validate(true)
        .encode()
        .unwrap();
    assert!(matches!(
        wit_component::decode(&component).unwrap(),
        DecodedWasm::Component(..)
    ));
    component
}

/// A package that depends on compiled components, published to a registry. Each decodes with a
/// synthesized `root:component` package for its own world, which must not end up in the
/// dependencies: with two, they collide. With `with_shared`, the package also depends on
/// `example:shared`, which the components carry partial copies of, from its own WIT: with one
/// component, the case of bytecodealliance/wasm-pkg-tools#191 (WASI from a registry).
#[rstest]
#[tokio::test]
async fn test_component_deps(
    #[values(&["a", "b"][..], &["a"][..])] components: &[&str],
    #[values(false, true)] with_shared: bool,
    #[values(OutputType::Wasm, OutputType::Wit)] output: OutputType,
) {
    let (_temp, fixture_path) = common::load_fixture("component-deps").await.unwrap();
    let project_path = fixture_path.join("project");
    let mut world = String::from("package example:project;\n\nworld project {\n");
    for name in components {
        let iface = if *name == "a" { "greet" } else { "count" };
        world.push_str(&format!("    import example:{name}/{iface}@0.1.0;\n"));
    }
    if with_shared {
        world.push_str("    import example:shared/extra@0.1.0;\n");
    }
    world.push_str("}\n");
    tokio::fs::create_dir_all(project_path.join("wit"))
        .await
        .unwrap();
    tokio::fs::write(project_path.join("wit/world.wit"), world)
        .await
        .unwrap();

    // A local registry, `<root>/<namespace>/<name>/<version>.wasm`, holding the components
    let registry = fixture_path.join("registry");
    let mut digests = HashMap::new();
    for name in components {
        let bytes = component(if *name == "a" {
            COMPONENT_A
        } else {
            COMPONENT_B
        });
        let hex: String = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        digests.insert(format!("example:{name}"), format!("sha256:{hex}"));
        let dir = registry.join("example").join(name);
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("0.1.0.wasm"), bytes)
            .await
            .unwrap();
    }
    let config = Config::from_toml(&format!(
        "default_registry = \"local\"\n\n[registry.\"local\"]\ntype = \"local\"\n\n[registry.\"local\".local]\nroot = '{}'\n",
        registry.display()
    ))
    .unwrap();
    let cache_dir = tempfile::tempdir().unwrap();
    let client = CachingClient::new(
        Some(Client::new(config)),
        FileCache::new(cache_dir.path()).await.unwrap(),
    );

    let manifest = Manifest {
        overrides: with_shared.then(|| {
            HashMap::from([(
                "example:shared".to_string(),
                Override {
                    path: Some(fixture_path.join("shared/wit")),
                    version: None,
                },
            )])
        }),
        ..Default::default()
    };
    let mut lock = LockFile::new_with_path([], project_path.join("wkg.lock"))
        .await
        .expect("Should be able to create a new lock file");

    wit::fetch_dependencies(
        &manifest,
        project_path.join("wit"),
        &mut lock,
        client,
        output,
    )
    .await
    .unwrap_or_else(|e| panic!("Should be able to fetch the dependencies: {e:#}"));

    let mut deps_dir = tokio::fs::read_dir(project_path.join("wit/deps"))
        .await
        .expect("Should be able to read the deps directory");
    let mut deps = Vec::new();
    while let Ok(Some(entry)) = deps_dir.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        deps.push(name.trim_end_matches(".wasm").to_string());
    }
    deps.sort();
    let mut expected: Vec<String> = components
        .iter()
        .map(|name| format!("example-{name}-0.1.0"))
        .collect();
    if with_shared || matches!(output, OutputType::Wit) {
        // WIT output writes every package the dependencies use; wasm output writes one file per
        // dependency, each carrying what it uses
        expected.push("example-shared-0.1.0".to_string());
    }
    assert_eq!(deps, expected, "no root-component in the deps");

    // wit-parser panics on a deps directory holding a package both as WIT and inside another
    // dependency's binary package ("attempting to re-add package"); the same happens when the
    // dependencies are published as WIT packages, so it's not about components
    if !(with_shared && matches!(output, OutputType::Wasm)) {
        let mut resolve = Resolve::default();
        resolve
            .push_dir(project_path.join("wit"))
            .unwrap_or_else(|e| panic!("Should be able to parse the package with its deps: {e:#}"));
    }

    // The lock file pins the components themselves: their digests are those of the .wasm files
    let locked: HashMap<String, String> = lock
        .packages
        .iter()
        .map(|p| (p.name.to_string(), p.versions[0].digest.to_string()))
        .collect();
    assert_eq!(locked, digests);
}

async fn build_component(fixture_path: &Path) {
    let output = Command::new(env!("CARGO"))
        .current_dir(fixture_path)
        .arg("build")
        .output()
        .await
        .expect("Should be able to execute build command");
    assert!(
        output.status.success(),
        "Should be able to build the component successfully. Exited with error code: {}\nStdout:\n\n{}\n\nStderr:\n\n{}",
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
