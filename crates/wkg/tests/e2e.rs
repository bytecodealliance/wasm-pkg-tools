#[cfg(feature = "docker-tests")]
use wasm_pkg_client::{Version, VersionInfo};

#[cfg(feature = "docker-tests")]
use crate::common::{map_transitive_local_namespaces, publish_transitive_local};

mod common;

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn build_and_publish_with_metadata() {
    use oci_client::{Reference, client::ClientConfig, manifest::OciManifest};
    use wasm_pkg_core::manifest::{MANIFEST_FILE_NAME, Manifest};

    let (config, registry, _container) = common::start_registry().await;

    let fixture = common::load_fixture("wasi-http").await;

    let status = fixture
        .command_with_config(&config)
        .await
        .args(["wit", "build"])
        .status()
        .await
        .expect("Should be able to build wit packagee");
    assert!(status.success(), "Build should succeed");

    let namespace_mapped_config = common::map_namespace(&config, "wasi", &registry);
    let status = fixture
        .command_with_config(&namespace_mapped_config)
        .await
        .args(["publish", "wasi:http@0.2.0.wasm"])
        .status()
        .await
        .expect("Should be able to publish wit package");
    assert!(status.success(), "Publish should succeed");

    // Now fetch the manifest and verify the annotations are present
    let client = oci_client::Client::new(ClientConfig {
        protocol: oci_client::client::ClientProtocol::Http,
        ..Default::default()
    });

    let reference: Reference = format!("{registry}/wasi/http:0.2.0").parse().unwrap();
    let (manifest, _) = client
        .pull_manifest(&reference, &oci_client::secrets::RegistryAuth::Anonymous)
        .await
        .expect("Should be able to fetch manifest");

    let manifest = if let OciManifest::Image(m) = manifest {
        m
    } else {
        panic!("OciManifest should be an image manifest");
    };

    let layer = manifest
        .layers
        .first()
        .expect("OciManifest should have at least one layer");
    let layer_annotations = layer
        .annotations
        .as_ref()
        .expect("Layer should have annotations");
    assert_eq!(
        layer_annotations
            .get(oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_TITLE)
            .expect("layer missing image.title"),
        "http.wasm",
        "layer title should be the package name with .wasm suffix",
    );

    let annotations = manifest
        .annotations
        .expect("OciManifest should have annotations");

    let manifest = Manifest::load_from_path(fixture.fixture_path.join(MANIFEST_FILE_NAME))
        .expect("Should be able to load wkg manifest");
    let meta = manifest.metadata.expect("Should have metadata");

    assert_eq!(
        annotations
            .get("org.opencontainers.image.version")
            .expect("Should have version"),
        "0.2.0",
        "Version should be 0.2.0"
    );
    assert_eq!(
        annotations.get("org.opencontainers.image.description"),
        meta.description.as_ref(),
        "Description should match"
    );
    assert_eq!(
        annotations.get("org.opencontainers.image.licenses"),
        meta.licenses.as_ref(),
        "License should match"
    );
    assert_eq!(
        annotations.get("org.opencontainers.image.source"),
        meta.source.as_ref(),
        "Source should match"
    );
    assert_eq!(
        annotations.get("org.opencontainers.image.url"),
        meta.homepage.as_ref(),
        "Name should match"
    );
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn oci_push_sets_layer_title() {
    use oci_client::{Reference, client::ClientConfig, manifest::OciManifest};

    let (_config, registry, _container) = common::start_registry().await;

    let fixture = common::load_fixture("wasi-http").await;
    let status = fixture
        .command()
        .args(["wit", "build"])
        .status()
        .await
        .expect("Should be able to build wit package");
    assert!(status.success(), "Build should succeed");

    let wasm_file = fixture.fixture_path.join("wasi:http@0.2.0.wasm");
    let image_ref = format!("{registry}/wasi/http:0.2.0");
    let status = fixture
        .command()
        .args(["oci", "push", "--insecure", registry.as_ref()])
        .arg(&image_ref)
        .arg(&wasm_file)
        .status()
        .await
        .expect("Should be able to run wkg oci push");
    assert!(status.success(), "`wkg oci push` should succeed");

    let client = oci_client::Client::new(ClientConfig {
        protocol: oci_client::client::ClientProtocol::Http,
        ..Default::default()
    });
    let reference: Reference = image_ref.parse().unwrap();
    let (manifest, _) = client
        .pull_manifest(&reference, &oci_client::secrets::RegistryAuth::Anonymous)
        .await
        .expect("Should be able to fetch manifest");
    let manifest = match manifest {
        OciManifest::Image(m) => m,
        _ => panic!("OciManifest should be an image manifest"),
    };
    let layer = manifest
        .layers
        .first()
        .expect("manifest should have a wasm layer");
    let layer_annotations = layer
        .annotations
        .as_ref()
        .expect("wasm layer should have annotations");
    assert_eq!(
        layer_annotations
            .get(oci_client::annotations::ORG_OPENCONTAINERS_IMAGE_TITLE)
            .expect("layer should have image.title"),
        "wasi:http@0.2.0.wasm",
        "layer title should be the pushed file's basename",
    );
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn publish_workspace_packages() {
    let (config, registry, _container) = common::start_registry().await;

    let mapped = map_transitive_local_namespaces(&config, &registry);
    let fixture = publish_transitive_local(&mapped).await;

    assert!(
        fixture.fixture_path.join("wkg.toml").exists(),
        "fixture must include the workspace manifest copied from \
         crates/wasm-pkg-core/tests/fixtures/transitive-local/wkg.toml",
    );

    let client = wasm_pkg_client::Client::new(mapped);
    let expected_version = "0.1.0".parse::<Version>().unwrap();
    for name in [
        "example-a:foo",
        "example-b:bar",
        "example-c:baz",
        "example-c:nested",
        "example-d:foo",
    ] {
        let pkg = name.parse().unwrap();
        let versions = client
            .list_all_versions(&pkg)
            .await
            .unwrap_or_else(|e| panic!("list versions for {name}: {e:#}"));
        std::assert_matches!(
            &versions[..],
            [VersionInfo { version, .. }] if version == &expected_version,
            "{name} should have exactly one published version",
        );
    }
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn fetch_workspace_packages() {
    use wasm_pkg_core::lock::{LOCK_FILE_NAME, LockFile};

    let (config, registry, _container) = common::start_registry().await;
    let mapped = map_transitive_local_namespaces(&config, &registry);
    let _publisher = publish_transitive_local(&mapped).await;

    let fixture = common::load_fixture("fetch-workspace").await;
    let status = fixture
        .command_with_config(&mapped)
        .await
        .arg("fetch")
        .status()
        .await
        .expect("spawn wkg fetch");
    assert!(
        status.success(),
        "`wkg fetch` in fetch-workspace should succeed"
    );

    let lock_path = fixture.fixture_path.join(LOCK_FILE_NAME);
    assert!(lock_path.exists(), "`wkg fetch` should create wkg.lock",);
    let lock = LockFile::load_from_path(&lock_path, true)
        .await
        .expect("load fetch-workspace wkg.lock");
    let expected_version = "0.1.0".parse::<Version>().unwrap();
    for expected_pkgs in ["example-a:foo", "example-d:foo"] {
        let pkg = expected_pkgs.parse().unwrap();
        let entry = lock
            .packages
            .iter()
            .find(|p| p.name == pkg)
            .unwrap_or_else(|| {
                panic!(
                    "wkg.lock should contain {expected_pkgs}; had: {:?}",
                    lock.packages
                        .iter()
                        .map(|p| p.name.to_string())
                        .collect::<Vec<_>>()
                )
            });
        assert!(
            entry.versions.iter().any(|v| v.version == expected_version),
            "{expected_pkgs} should be locked at {expected_version}; entry: {entry:?}",
        );
    }
}

#[cfg(feature = "docker-tests")]
#[tokio::test]
async fn update_workspace_packages() {
    use wasm_pkg_core::{
        lock::{LOCK_FILE_NAME, LockFile},
        manifest::WORKSPACE_OUT_DIR,
        wit::WIT_DEPS_DIR,
    };

    let (config, registry, _container) = common::start_registry().await;
    let mapped = map_transitive_local_namespaces(&config, &registry);
    let _publisher = publish_transitive_local(&mapped).await;

    let fixture = common::load_fixture("fetch-workspace").await;
    let status = fixture
        .command_with_config(&mapped)
        .await
        .arg("update")
        .status()
        .await
        .expect("spawn wkg update");
    assert!(
        status.success(),
        "`wkg update` in fetch-workspace should succeed"
    );

    // `update` must use the same workspace layout as `fetch`: one root lock file and deps
    // aggregated under `<root>/wkg/deps`, not a per-member `wit/deps`.
    let lock_path = fixture.fixture_path.join(LOCK_FILE_NAME);
    assert!(
        lock_path.exists(),
        "`wkg update` should create a workspace wkg.lock"
    );
    assert!(
        fixture
            .fixture_path
            .join(WORKSPACE_OUT_DIR)
            .join(WIT_DEPS_DIR)
            .exists(),
        "`wkg update` should aggregate deps under <root>/wkg/deps"
    );
    for member in ["fetch-a", "fetch-d"] {
        assert!(
            !fixture
                .fixture_path
                .join(member)
                .join("wit")
                .join(WIT_DEPS_DIR)
                .exists(),
            "`wkg update` should not vendor into member {member}",
        );
    }

    let lock = LockFile::load_from_path(&lock_path, true)
        .await
        .expect("load fetch-workspace wkg.lock");
    let expected_version = "0.1.0".parse::<Version>().unwrap();
    for expected_pkgs in ["example-a:foo", "example-d:foo"] {
        let pkg = expected_pkgs.parse().unwrap();
        let entry = lock
            .packages
            .iter()
            .find(|p| p.name == pkg)
            .unwrap_or_else(|| {
                panic!(
                    "wkg.lock should contain {expected_pkgs}; had: {:?}",
                    lock.packages
                        .iter()
                        .map(|p| p.name.to_string())
                        .collect::<Vec<_>>()
                )
            });
        assert!(
            entry.versions.iter().any(|v| v.version == expected_version),
            "{expected_pkgs} should be locked at {expected_version}; entry: {entry:?}",
        );
    }
}

#[tokio::test]
async fn fetch_from_member_subdirectory_uses_member_context() {
    let fixture = common::load_fixture("fetch-workspace-member").await;
    let member = fixture.fixture_path.join("member/wit");
    let subdir = member.join("subdir");
    let mut command = fixture.command();
    command.current_dir(&subdir).args(["fetch", "."]);

    let status = command.status().await.expect("spawn wkg fetch");
    assert!(status.success(), "member fetch should succeed");
    assert!(
        member.join("wkg.lock").exists(),
        "member fetch should create a member lock file"
    );
    assert!(
        !fixture.fixture_path.join("wkg.lock").exists(),
        "member fetch should not create a workspace lock file"
    );
}

#[tokio::test]
async fn update_revendors_deps_and_lock() {
    let config = wasi_dev_config();
    let fixture = common::load_fixture("wasi-http").await;
    let vendored = fixture
        .fixture_path
        .join("wit/deps/wasi-clocks-0.2.0/package.wit");

    let status = fixture
        .command_with_config(&config)
        .await
        .arg("update")
        .status()
        .await
        .expect("spawn wkg update");
    assert!(status.success(), "`wkg update` should succeed");
    assert!(
        fixture.fixture_path.join("wkg.lock").exists(),
        "`wkg update` should create wkg.lock"
    );
    assert!(vendored.exists(), "`wkg update` should vendor deps");

    // Re-running has to work over an already populated deps directory, which is the path that
    // clears and rewrites it.
    let status = fixture
        .command_with_config(&config)
        .await
        .arg("update")
        .status()
        .await
        .expect("spawn second wkg update");
    assert!(
        status.success(),
        "`wkg update` should be repeatable over existing deps"
    );
    assert!(vendored.exists(), "deps should still be vendored");
}

/// An explicit config that maps `wasi` to `wasi.dev`, so the `wasi-http` fixture's foreign
/// dependencies can be resolved without a local registry.
fn wasi_dev_config() -> wasm_pkg_client::Config {
    let mut config = wasm_pkg_client::Config::empty();
    config.set_namespace_registry(
        "wasi".parse().unwrap(),
        wasm_pkg_client::RegistryMapping::Registry("wasi.dev".parse().unwrap()),
    );
    config
}

#[tokio::test]
pub async fn check() {
    let config = wasi_dev_config();

    let fixture = common::load_fixture("wasi-http").await;
    let output = fixture.temp_dir.path().join("out");

    let get = fixture
        .command_with_config(&config)
        .await
        .arg("get")
        .arg("wasi:http")
        .arg("--output")
        .arg(&output)
        .status()
        .await
        .unwrap();
    assert!(get.success());

    let check_same = fixture
        .command_with_config(&config)
        .await
        .arg("get")
        .arg("--check")
        .arg("wasi:http")
        .arg("--output")
        .arg(&output)
        .status()
        .await
        .unwrap();
    assert!(check_same.success());

    std::fs::write(&output, vec![1, 2, 3, 4]).expect("overwrite output with bogus contents");

    let check_diff = fixture
        .command_with_config(&config)
        .await
        .arg("get")
        .arg("--check")
        .arg("wasi:http")
        .arg("--output")
        .arg(output)
        .status()
        .await
        .unwrap();
    assert!(!check_diff.success());
}

#[tokio::test]
async fn skip_dupes_preserves_existing_release_without_semver_checks() {
    let root = tempfile::tempdir().unwrap();
    let registry = root.path().join("registry");
    let fixture = common::Fixture {
        fixture_path: root.path().to_owned(),
        temp_dir: root,
    };
    let config = wasm_pkg_client::Config::from_toml(&format!(
        "default_registry = 'local'\n[registry.local]\ntype = 'local'\n[registry.local.local]\nroot = '{}'",
        registry.display()
    )).unwrap();

    let wit = fixture.fixture_path.join("wit");
    std::fs::create_dir(&wit).unwrap();
    let publish = |version: &'static str, ty: &'static str| {
        let fixture = &fixture;
        let config = &config;
        let wit = &wit;
        async move {
            std::fs::write(
                wit.join("pkg.wit"),
                format!("package demo:pkg@{version}; world api {{ export read: func() -> {ty}; }}"),
            )
            .unwrap();
            let mut build = fixture.command_with_config(config).await;
            let output = build
                .args(["wit", "build", "-o", "package.wasm"])
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let out = fixture
                .command_with_config(config)
                .await
                .args([
                    "publish",
                    "--skip-dupes",
                    "--skip-semver-check",
                    "package.wasm",
                ])
                .output()
                .await
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    };

    publish("1.0.0", "u32").await;
    let old = registry.join("demo/pkg/1.0.0.wasm");
    let original = std::fs::read(&old).unwrap();
    publish("1.0.0", "string").await;
    assert_eq!(
        std::fs::read(&old).unwrap(),
        original,
        "duplicate overwrote the published package"
    );
    publish("1.0.1", "string").await;
    assert!(registry.join("demo/pkg/1.0.1.wasm").is_file());
}
