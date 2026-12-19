use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Result;
use assert_cmd::prelude::*;
use assert_fs::prelude::*;
use bytes::Bytes;
use http_body_util::BodyExt;
use indoc::formatdoc;
use regex::escape;
use serde_json::json;
use sha2::{Digest, Sha256};
use wiremock::matchers::{basic_auth, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use uv_redacted::SafeUrl;
use uv_static::EnvVars;
use uv_test::uv_snapshot;

/// Separate directory entries remain valid when their contents are hard-linked.
#[tokio::test]
async fn download_existing_case_distinct_hardlinks() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.13"]);
    let archive = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0.tar.gz"),
    )?;
    let hash = hex::encode(Sha256::digest(&archive));
    let first = context.temp_dir.child("pkgs/Archive.tar.gz");
    let second = context.temp_dir.child("pkgs/archive.tar.gz");
    first.write_binary(&archive)?;
    let case_insensitive = second.exists();
    if !case_insensitive {
        fs_err::hard_link(first.path(), second.path())?;
    }
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = []
    "#,
    )?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.13"
        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "first" }}, {{ name = "second" }}]
        [[package]]
        name = "first"
        version = "0.1.0"
        source = {{ url = "https://example.com/Archive.tar.gz", subdirectory = "first" }}
        sdist = {{ hash = "sha256:{hash}" }}
        [[package]]
        name = "second"
        version = "0.1.0"
        source = {{ url = "https://example.com/archive.tar.gz", subdirectory = "second" }}
        sdist = {{ hash = "sha256:{hash}" }}
    "#})?;
    let before = context.read_bytes("uv.lock");
    if case_insensitive {
        uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
        exit_code: 2 (failure)
        ----- stderr -----
        Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
        error: selected artifact filenames collide on the destination filesystem
        ");
    } else {
        uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
        exit_code: 0 (success)
        ----- stderr -----
        Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
        Downloaded 0 artifacts (2 already existed) to pkgs
        ");
        assert_eq!(
            fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
            2
        );
    }
    assert_eq!(fs_err::read(first.path())?, archive);
    assert_eq!(fs_err::read(second.path())?, archive);
    assert_eq!(context.read_bytes("uv.lock"), before);
    Ok(())
}

/// Filename equivalence follows the output volume, including case-insensitive volumes.
#[tokio::test]
async fn download_case_distinct_source_filenames() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.13"]);
    let server = MockServer::start().await;
    let first = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0.tar.gz"),
    )?;
    let mut second = first.clone();
    second.push(b'\n');
    let first_hash = hex::encode(Sha256::digest(&first));
    let second_hash = hex::encode(Sha256::digest(&second));
    context.temp_dir.child("case-probe").touch()?;
    let case_insensitive = context.temp_dir.child("CASE-PROBE").exists();
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = []
    "#,
    )?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.13"
        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "first" }}, {{ name = "second" }}]
        [[package]]
        name = "first"
        version = "0.1.0"
        source = {{ url = "{server}/first/Archive.tar.gz" }}
        sdist = {{ hash = "sha256:{first_hash}" }}
        [[package]]
        name = "second"
        version = "0.1.0"
        source = {{ url = "{server}/second/archive.tar.gz" }}
        sdist = {{ hash = "sha256:{second_hash}" }}
    "#, server = server.uri()})?;
    Mock::given(method("GET"))
        .and(path("/first/Archive.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(first.clone()))
        .expect(u64::from(!case_insensitive))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/second/archive.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(second.clone()))
        .expect(u64::from(!case_insensitive))
        .mount(&server)
        .await;
    let before = context.read_bytes("uv.lock");
    if case_insensitive {
        uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("-o").arg("pkgs"), @r"
        exit_code: 2 (failure)
        ----- stderr -----
        Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
        error: selected artifact filenames collide on the destination filesystem
        ");
        assert_eq!(
            fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
            0
        );
    } else {
        uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("-o").arg("pkgs"), @r"
        exit_code: 0 (success)
        ----- stderr -----
        Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
        Downloaded 2 artifacts (0 already existed) to pkgs
        ");
        assert_eq!(context.read_bytes("pkgs/Archive.tar.gz"), first);
        assert_eq!(context.read_bytes("pkgs/archive.tar.gz"), second);
        assert_eq!(
            fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
            2
        );
    }
    assert_eq!(context.read_bytes("uv.lock"), before);
    Ok(())
}

/// Unicode-equivalent names collide only on filesystems that treat them as aliases.
#[test]
fn download_unicode_equivalent_source_filenames() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.13"]);
    let first_name = "é.tar.gz";
    let second_name = "e\u{0301}.tar.gz";
    let archive = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0.tar.gz"),
    )?;
    let first = context.temp_dir.child("first").child(first_name);
    let second = context.temp_dir.child("second").child(second_name);
    first.write_binary(&archive)?;
    second.write_binary(&archive)?;
    let normalization_insensitive = context.temp_dir.child("first").child(second_name).exists();
    let first_url = SafeUrl::from_file_path(first.path())
        .map_err(|()| anyhow::anyhow!("invalid fixture path"))?;
    let second_url = SafeUrl::from_file_path(second.path())
        .map_err(|()| anyhow::anyhow!("invalid fixture path"))?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = []
    "#,
    )?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.13"
        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "first" }}, {{ name = "second" }}]
        [[package]]
        name = "first"
        version = "0.1.0"
        source = {{ url = "{first_url}" }}
        [[package]]
        name = "second"
        version = "0.1.0"
        source = {{ url = "{second_url}" }}
    "#})?;
    let before = context.read_bytes("uv.lock");
    if normalization_insensitive {
        uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
        exit_code: 2 (failure)
        ----- stderr -----
        Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
        error: selected artifact filenames collide on the destination filesystem
        ");
        assert_eq!(
            fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
            0
        );
        let output = context.temp_dir.child("pkgs").child(first_name);
        output.write_binary(&archive)?;
        uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
        exit_code: 2 (failure)
        ----- stderr -----
        Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
        error: selected artifact filenames collide on the destination filesystem
        ");
        assert_eq!(fs_err::read(output.path())?, archive);
        assert_eq!(
            fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
            1
        );
    } else {
        uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
        exit_code: 0 (success)
        ----- stderr -----
        Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
        Downloaded 2 artifacts (0 already existed) to pkgs
        ");
        assert_eq!(context.read_bytes(format!("pkgs/{first_name}")), archive);
        assert_eq!(context.read_bytes(format!("pkgs/{second_name}")), archive);
        assert_eq!(
            fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
            2
        );
    }
    assert_eq!(context.read_bytes("uv.lock"), before);
    Ok(())
}

/// A successful HTTP status must not publish an incomplete unhashed locked wheel.
#[tokio::test]
async fn download_proxy_rejects_no_content_without_hash() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index");
    let origin = MockServer::start().await;
    let proxy = MockServer::start().await;

    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok==1.0.0"]
        [[tool.uv.index]]
        name = "upstream"
        url = "{origin}/simple/"
        artifact-base-url = "{origin}/packages/"
        default = true
    "#, origin=origin.uri()})?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"
        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "ok" }}]
        [[package]]
        name = "ok"
        version = "1.0.0"
        source = {{ registry = "{origin}/simple/" }}
        wheels = [{{ url = "{origin}/packages/ok-1.0.0-py3-none-any.whl", size = 875 }}]
    "#, origin=origin.uri()})?;
    let before = context.read_bytes("uv.lock");
    Mock::given(method("GET"))
        .and(path("/files/ok-1.0.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&proxy)
        .await;
    let mut filters = vec![(escape(&proxy.uri()), "[PROXY]".to_owned())];
    filters.extend(
        context
            .filters()
            .into_iter()
            .map(|(pattern, replacement)| (pattern.to_owned(), replacement.to_owned())),
    );
    uv_snapshot!(filters, context.download()
        .arg("--frozen").arg("-o").arg("pkgs")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror={}/simple/", proxy.uri()))
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "upstream")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", proxy.uri())), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: failed to fetch `[PROXY]/files/ok-1.0.0-py3-none-any.whl`: HTTP 204 No Content
    ");
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    assert_eq!(context.read_bytes("uv.lock"), before);
    assert!(
        origin
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    Ok(())
}

/// A successful HTTP status must not publish an incomplete unhashed locked wheel.
#[tokio::test]
async fn download_proxy_rejects_partial_content_without_hash() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index");
    let origin = MockServer::start().await;
    let proxy = MockServer::start().await;
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok==1.0.0"]
        [[tool.uv.index]]
        name = "upstream"
        url = "{origin}/simple/"
        artifact-base-url = "{origin}/packages/"
        default = true
    "#, origin=origin.uri()})?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"
        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "ok" }}]
        [[package]]
        name = "ok"
        version = "1.0.0"
        source = {{ registry = "{origin}/simple/" }}
        wheels = [{{ url = "{origin}/packages/ok-1.0.0-py3-none-any.whl", size = 875 }}]
    "#, origin=origin.uri()})?;
    let before = context.read_bytes("uv.lock");
    Mock::given(method("GET"))
        .and(path("/files/ok-1.0.0-py3-none-any.whl"))
        .respond_with(
            ResponseTemplate::new(206)
                .set_body_bytes(&wheel[..64])
                .insert_header("Content-Range", format!("bytes 0-63/{}", wheel.len())),
        )
        .expect(1)
        .mount(&proxy)
        .await;
    let mut filters = vec![(escape(&proxy.uri()), "[PROXY]".to_owned())];
    filters.extend(
        context
            .filters()
            .into_iter()
            .map(|(pattern, replacement)| (pattern.to_owned(), replacement.to_owned())),
    );
    uv_snapshot!(filters, context.download()
        .arg("--frozen").arg("-o").arg("pkgs")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror={}/simple/", proxy.uri()))
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "upstream")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", proxy.uri())), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: failed to fetch `[PROXY]/files/ok-1.0.0-py3-none-any.whl`: HTTP 206 Partial Content
    ");
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    assert_eq!(context.read_bytes("uv.lock"), before);
    assert!(
        origin
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    Ok(())
}

/// Registry sizes remain advisory when a complete wheel matches its locked hash.
#[tokio::test]
async fn download_proxy_registry_size_is_advisory() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index");
    let origin = MockServer::start().await;
    let proxy = MockServer::start().await;
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok==1.0.0"]
        [[tool.uv.index]]
        name = "upstream"
        url = "{origin}/simple/"
        artifact-base-url = "{origin}/packages/"
        default = true
    "#, origin=origin.uri()})?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"
        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "ok" }}]
        [[package]]
        name = "ok"
        version = "1.0.0"
        source = {{ registry = "{origin}/simple/" }}
        wheels = [{{ url = "{origin}/packages/ok-1.0.0-py3-none-any.whl", hash = "sha256:79f0b33e6ce1e09eaa1784c8eee275dfe84d215d9c65c652f07c18e85fdaac5f", size = 1 }}]
    "#, origin=origin.uri()})?;
    let before = context.read_bytes("uv.lock");
    Mock::given(method("GET"))
        .and(path("/files/ok-1.0.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel.clone()))
        .expect(1)
        .mount(&proxy)
        .await;
    let mut filters = vec![(escape(&proxy.uri()), "[PROXY]".to_owned())];
    filters.extend(
        context
            .filters()
            .into_iter()
            .map(|(pattern, replacement)| (pattern.to_owned(), replacement.to_owned())),
    );
    uv_snapshot!(filters, context.download()
        .arg("--frozen").arg("-o").arg("pkgs")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror={}/simple/", proxy.uri()))
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "upstream")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", proxy.uri())), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        1
    );
    assert_eq!(context.read_bytes("pkgs/ok-1.0.0-py3-none-any.whl"), wheel);
    assert_eq!(context.read_bytes("uv.lock"), before);
    assert!(
        origin
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    let requests = proxy
        .received_requests()
        .await
        .ok_or_else(|| anyhow::anyhow!("proxy did not record requests"))?;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].headers[http::header::ACCEPT_ENCODING],
        "identity"
    );
    Ok(())
}

/// Two package subdirectories in one pinned archive need only one output file.
#[tokio::test]
async fn download_shared_source_archive() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.13"]);
    let server = MockServer::start().await;
    let archive = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0.tar.gz"),
    )?;
    let hash = hex::encode(Sha256::digest(&archive));
    let url = format!("{}/bundle.tar.gz", server.uri());
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = []
    "#,
    )?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.13"
        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "first" }}, {{ name = "second" }}]
        [[package]]
        name = "first"
        version = "0.1.0"
        source = {{ url = "{url}", subdirectory = "first" }}
        sdist = {{ hash = "sha256:{hash}" }}
        [[package]]
        name = "second"
        version = "0.1.0"
        source = {{ url = "{url}", subdirectory = "second" }}
        sdist = {{ hash = "sha256:{hash}" }}
    "#})?;
    Mock::given(method("GET"))
        .and(path("/bundle.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(archive.clone()))
        .expect(1)
        .mount(&server)
        .await;
    let before = context.read_bytes("uv.lock");
    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert_eq!(context.read_bytes("pkgs/bundle.tar.gz"), archive);
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        1
    );
    assert_eq!(context.read_bytes("uv.lock"), before);
    Ok(())
}

/// Two subdirectories still share an artifact when the frozen lock has no hashes.
#[tokio::test]
async fn download_shared_source_archive_without_hash() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.13"]);
    let server = MockServer::start().await;
    let archive = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0.tar.gz"),
    )?;
    let url = format!("{}/bundle.tar.gz", server.uri());
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = []
    "#,
    )?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.13"
        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "first" }}, {{ name = "second" }}]
        [[package]]
        name = "first"
        version = "0.1.0"
        source = {{ url = "{url}", subdirectory = "first" }}
        [[package]]
        name = "second"
        version = "0.1.0"
        source = {{ url = "{url}", subdirectory = "second" }}
    "#})?;
    let before = context.read_bytes("uv.lock");
    Mock::given(method("GET"))
        .and(path("/bundle.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(archive.clone()))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert_eq!(context.read_bytes("pkgs/bundle.tar.gz"), archive);
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        1
    );
    assert_eq!(context.read_bytes("uv.lock"), before);
    Ok(())
}

/// A later source can match one of several digests, but two digests for the same
/// algorithm must agree even if the wheelhouse already contains the archive.
#[test]
fn download_shared_archive_validates_merged_hashes() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.13"]);
    let archive = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0.tar.gz"),
    )?;
    let first = context.temp_dir.child("first/bundle.tar.gz");
    let second = context.temp_dir.child("second/bundle.tar.gz");
    first.write_binary(&archive)?;
    second.write_binary(&archive)?;
    let first_url = SafeUrl::from_file_path(first.path())
        .map_err(|()| anyhow::anyhow!("invalid fixture path"))?;
    let second_url = SafeUrl::from_file_path(second.path())
        .map_err(|()| anyhow::anyhow!("invalid fixture path"))?;
    let sha256 = hex::encode(Sha256::digest(&archive));
    let sha512 = hex::encode(sha2::Sha512::digest(&archive));
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = []
    "#,
    )?;
    let lock = formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.13"
        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "alpha" }}, {{ name = "beta" }}, {{ name = "gamma" }}]
        [[package]]
        name = "alpha"
        version = "0.1.0"
        source = {{ url = "{first_url}", subdirectory = "alpha" }}
        sdist = {{ hash = "sha256:{sha256}" }}
        [[package]]
        name = "beta"
        version = "0.1.0"
        source = {{ url = "{first_url}", subdirectory = "beta" }}
        sdist = {{ hash = "sha512:{sha512}" }}
        [[package]]
        name = "gamma"
        version = "0.1.0"
        source = {{ url = "{second_url}" }}
        sdist = {{ hash = "sha256:{sha256}" }}
    "#};
    let lockfile = context.temp_dir.child("uv.lock");
    lockfile.write_str(&lock)?;

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert_eq!(context.read_bytes("pkgs/bundle.tar.gz"), archive);
    assert_eq!(context.read("uv.lock"), lock);

    let different = hex::encode(Sha256::digest(b"different archive contents"));
    let lock = lock.replace(&format!("sha512:{sha512}"), &format!("sha256:{different}"));
    lockfile.write_str(&lock)?;
    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    error: conflicting sha256 hashes for selected artifact filename `bundle.tar.gz`
    ");
    assert_eq!(context.read_bytes("pkgs/bundle.tar.gz"), archive);
    assert_eq!(context.read("uv.lock"), lock);
    Ok(())
}

/// A registry wheel keeps the published basename from the lockfile.
#[test]
fn download_preserves_registry_wheel_basename() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    let hash = hex::encode(Sha256::digest(&wheel));
    let filename = "OK-1.0.0-py3-none-any.whl";
    let source = context.temp_dir.child("files").child(filename);
    source.write_binary(&wheel)?;
    let url = SafeUrl::from_file_path(source.path())
        .map_err(|()| anyhow::anyhow!("invalid fixture path"))?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok"]
    "#,
    )?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"
        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "ok" }}]
        [[package]]
        name = "ok"
        version = "1.0.0"
        source = {{ registry = "https://pypi.org/simple" }}
        wheels = [{{ url = "{url}", hash = "sha256:{hash}" }}]
    "#})?;
    let before = context.read_bytes("uv.lock");

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    let entries = fs_err::read_dir(context.temp_dir.child("pkgs").path())?
        .collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].file_name(), filename);
    assert_eq!(fs_err::read(entries[0].path())?, wheel);
    assert_eq!(context.read_bytes("uv.lock"), before);
    Ok(())
}

/// A Simple API filename identifies the wheel even if its download URL has no filename.
#[tokio::test]
async fn download_uses_registry_filename_for_opaque_url() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let server = MockServer::start().await;
    let filename = "ok-1.0.0-py3-none-any.whl";
    let wheel = fs_err::read(context.workspace_root.join("test/links").join(filename))?;
    let hash = hex::encode(Sha256::digest(&wheel));
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok==1.0.0"]
    "#,
    )?;
    let response = json!({
        "meta": { "api-version": "1.1" },
        "name": "ok",
        "files": [{
            "filename": filename,
            "url": "../../files/opaque",
            "hashes": { "sha256": hash },
            "core-metadata": true,
            "upload-time": "2024-03-24T00:00:00Z"
        }]
    });
    Mock::given(method("GET"))
        .and(path("/simple/ok/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(response.to_string(), "application/vnd.pypi.simple.v1+json"),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/opaque.metadata"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("Metadata-Version: 2.3\nName: ok\nVersion: 1.0.0\n"),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/opaque"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel.clone()))
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.download()
        .arg("--default-index").arg(format!("{}/simple/", server.uri()))
        .arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert_eq!(context.read_bytes(format!("pkgs/{filename}")), wheel);
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        1
    );
    Ok(())
}

/// A valid filename can be close to `NAME_MAX` without room for a temporary suffix.
#[test]
#[cfg(unix)]
fn download_local_registry_long_wheel_filename() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    let hash = hex::encode(Sha256::digest(&wheel));
    let tags = (17..=25)
        .map(|minor| format!("manylinux_2_{minor}_x86_64"))
        .collect::<Vec<_>>()
        .join(".");
    let filename = format!("ok-1.0.0-py3-none-{tags}.whl");
    assert_eq!(filename.len(), 219);
    let artifact = context.temp_dir.child("files").child(&filename);
    artifact.write_binary(&wheel)?;
    let url = SafeUrl::from_file_path(artifact.path())
        .map_err(|()| anyhow::anyhow!("invalid fixture path"))?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok==1.0.0"]
    "#,
    )?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"
        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "ok" }}]
        [[package]]
        name = "ok"
        version = "1.0.0"
        source = {{ registry = "https://pypi.org/simple" }}
        wheels = [{{ url = "{url}", hash = "sha256:{hash}" }}]
    "#})?;
    let before = context.read_bytes("uv.lock");
    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline")
        .arg("--python-platform").arg("x86_64-manylinux_2_28").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert_eq!(
        fs_err::read(context.temp_dir.child("pkgs").child(filename).path())?,
        wheel
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        1
    );
    assert_eq!(context.read_bytes("uv.lock"), before);
    Ok(())
}

#[cfg(unix)]
use fs_err::os::unix::fs::symlink;

/// A local Simple index retains the registry lock hash on the file URL path.
#[test]
fn download_local_registry_checks_locked_hashes() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    let hash = hex::encode(Sha256::digest(&wheel));
    let artifact = context.temp_dir.child("files/ok-1.0.0-py3-none-any.whl");
    artifact.write_binary(&wheel)?;
    context.temp_dir.child("simple/ok/index.html").write_str(&format!(
        "<a href=\"../../files/ok-1.0.0-py3-none-any.whl#sha256={hash}\" data-upload-time=\"2024-03-24T00:00:00Z\">ok-1.0.0-py3-none-any.whl</a>"
    ))?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok==1.0.0"]
        [[tool.uv.index]]
        url = "./simple"
        default = true
    "#,
    )?;
    context.lock().arg("--offline").assert().success();
    let before = context.read_bytes("uv.lock");
    let artifact_url = SafeUrl::from_file_path(artifact.path())
        .map_err(|()| anyhow::anyhow!("invalid fixture path"))?;
    let mut filters = vec![(escape(artifact_url.as_str()), "[WHEEL-URL]".to_owned())];
    filters.extend(
        context
            .filters()
            .into_iter()
            .map(|(pattern, replacement)| (pattern.to_owned(), replacement.to_owned())),
    );
    artifact.write_binary(b"tampered")?;
    uv_snapshot!(filters, context.download().arg("--frozen").arg("--offline")
        .arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: hash mismatch for `[WHEEL-URL]`:
             expected sha256: 79f0b33e6ce1e09eaa1784c8eee275dfe84d215d9c65c652f07c18e85fdaac5f
             actual   sha256: d121be3103007b41edf96f8262925f8c7d61894afe9a041843b631f69445bc57
    ");
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    artifact.write_binary(&wheel)?;
    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline")
        .arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert_eq!(context.read_bytes("pkgs/ok-1.0.0-py3-none-any.whl"), wheel);
    assert_eq!(context.read_bytes("uv.lock"), before);
    Ok(())
}

/// An empty local registry wheel is rejected even when the frozen lock has no hash.
#[test]
fn download_rejects_empty_local_registry_wheel() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let source = context.temp_dir.child("files/ok-1.0.0-py3-none-any.whl");
    source.write_binary(b"")?;
    let url = SafeUrl::from_file_path(source.path())
        .map_err(|()| anyhow::anyhow!("invalid fixture path"))?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok"]
    "#,
    )?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"
        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "ok" }}]
        [[package]]
        name = "ok"
        version = "1.0.0"
        source = {{ registry = "https://pypi.org/simple" }}
        wheels = [{{ url = "{url}" }}]
    "#})?;
    let before = context.read_bytes("uv.lock");
    let mut filters = vec![(escape(url.as_str()), "[WHEEL-URL]".to_owned())];
    filters.extend(
        context
            .filters()
            .into_iter()
            .map(|(pattern, replacement)| (pattern.to_owned(), replacement.to_owned())),
    );

    uv_snapshot!(filters, context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: empty artifact from `[WHEEL-URL]`
    ");
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    assert_eq!(context.read_bytes("uv.lock"), before);
    Ok(())
}

/// A relative symlink in a find-links directory must materialize a usable regular file.
#[test]
#[cfg(unix)]
fn download_relative_wheel_symlink() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    context
        .temp_dir
        .child("links/pool/ok-1.0.0-py3-none-any.whl")
        .write_binary(&wheel)?;
    symlink(
        "pool/ok-1.0.0-py3-none-any.whl",
        context
            .temp_dir
            .child("links/ok-1.0.0-py3-none-any.whl")
            .path(),
    )?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok==1.0.0"]
    "#,
    )?;
    uv_snapshot!(context.filters(), context.download().arg("--offline")
        .arg("--no-index").arg("--find-links").arg("links").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    let dst = context.temp_dir.child("pkgs/ok-1.0.0-py3-none-any.whl");
    assert!(fs_err::symlink_metadata(dst.path())?.is_file());
    assert_eq!(fs_err::read(dst.path())?, wheel);
    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline")
        .arg("--no-index").arg("--find-links").arg("links").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 0 artifacts (1 already existed) to pkgs
    ");
    assert_eq!(fs_err::read(dst.path())?, wheel);
    Ok(())
}

/// An explicit full refresh permits regenerating a lock after a preview is disabled.
#[test]
fn download_refresh_disabled_preview_lock() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    context
        .temp_dir
        .child("ok-1.0.0-py3-none-any.whl")
        .write_binary(&wheel)?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok"]
        [tool.uv.sources]
        ok = { path = "ok-1.0.0-py3-none-any.whl" }
    "#,
    )?;
    context
        .lock()
        .arg("--offline")
        .arg("--preview-features")
        .arg("lock-without-metadata")
        .assert()
        .success();
    assert!(
        context
            .read("uv.lock")
            .contains("requires-preview-features")
    );
    uv_snapshot!(context.filters(), context.download().arg("--refresh").arg("--no-index")
        .arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert!(
        !context
            .read("uv.lock")
            .contains("requires-preview-features")
    );
    assert_eq!(context.read_bytes("pkgs/ok-1.0.0-py3-none-any.whl"), wheel);
    Ok(())
}

/// Upgrading refreshes the cache, but only an explicit full refresh can lower the lock revision.
#[test]
fn download_refresh_newer_revision() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.2.0"
        requires-python = ">=3.12"
    "#,
    )?;
    context.lock().arg("--offline").assert().success();
    let current = context.read("uv.lock");
    let mut lock = current.parse::<toml_edit::DocumentMut>()?;
    lock["revision"] = toml_edit::value(999);
    lock["package"][0]["version"] = toml_edit::value("0.1.0");
    let locked = lock.to_string();
    context.temp_dir.child("uv.lock").write_str(&locked)?;

    uv_snapshot!(context.filters(), context.download().arg("--upgrade").arg("-o").arg("pkgs"), @r"
    exit_code: 1 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 1 package in [TIME]
    error: The lockfile change would downgrade `uv.lock` from revision 999 to revision 5

    hint: Update uv to a newer version, or run `uv lock --refresh` to allow the downgrade.
    ");
    assert_eq!(context.read("uv.lock"), locked);
    assert!(!context.temp_dir.child("pkgs").exists());

    uv_snapshot!(context.filters(), context.download().arg("--refresh").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 1 package in [TIME]
    Downloaded 0 artifacts (0 already existed) to pkgs
    ");
    assert_eq!(context.read("uv.lock"), current);
    Ok(())
}

/// A single-project lock omits the member list. Only the implicit root is selectable.
#[test]
fn download_frozen_rejects_non_member() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok==1.0.0"]
        "#,
    )?;
    let links = context.workspace_root.join("test/links");
    context
        .lock()
        .arg("--offline")
        .arg("--no-index")
        .arg("--find-links")
        .arg(&links)
        .assert()
        .success();
    let lock_before = context.read_bytes("uv.lock");

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline")
        .arg("--package").arg("ok").arg("-o").arg("invalid"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Package `ok` not found in lockfile workspace
    ");
    assert!(!context.temp_dir.child("invalid").exists());

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline")
        .arg("--package").arg("project").arg("-o").arg("valid"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 1 artifact (0 already existed) to valid
    ");
    assert_eq!(
        context.read_bytes("valid/ok-1.0.0-py3-none-any.whl"),
        fs_err::read(links.join("ok-1.0.0-py3-none-any.whl"))?
    );
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    Ok(())
}

/// The manifest was relaxed after locking. The existing environment satisfies only the manifest.
#[test]
fn download_legacy_lock_selects_compatible_python() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12", "3.13"]);
    let filename = "ok-1.0.0-py3-none-any.whl";
    let wheel = fs_err::read(context.workspace_root.join("test/links").join(filename))?;
    context
        .temp_dir
        .child("links")
        .child(filename)
        .write_binary(&wheel)?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok"]
        "#,
    )?;
    context.temp_dir.child("uv.lock").write_str(
        r#"
        version = 1
        revision = 3
        requires-python = ">=3.13"

        [[package]]
        name = "project"
        version = "0.1.0"
        source = { virtual = "." }
        dependencies = [{ name = "ok" }]

        [[package]]
        name = "ok"
        version = "1.0.0"
        source = { registry = "links" }
        wheels = [{ path = "ok-1.0.0-py3-none-any.whl" }]
        "#,
    )?;
    context
        .venv()
        .arg("--python")
        .arg("3.12")
        .arg("--offline")
        .assert()
        .success();
    let environment = context.read_bytes(".venv/pyvenv.cfg");
    let lock_before = context.read_bytes("uv.lock");

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert_eq!(context.read_bytes(format!("pkgs/{filename}")), wheel);
    assert_eq!(context.read_bytes(".venv/pyvenv.cfg"), environment);
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    Ok(())
}

/// Git dependencies can contain wheels for another target. Their registry dependencies
/// are still part of the wheelhouse, even when building from source is disabled.
#[test]
fn download_skips_git_sources_before_wheel_selection() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.13"]);
    let filename = "ok-1.0.0-py3-none-any.whl";
    let wheel = fs_err::read(context.workspace_root.join("test/links").join(filename))?;
    context
        .temp_dir
        .child("links")
        .child(filename)
        .write_binary(&wheel)?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = ["library"]
        [tool.uv.sources]
        library = { git = "https://example.com/library.git" }
        "#,
    )?;
    context.temp_dir.child("uv.lock").write_str(
        r#"
        version = 1
        revision = 5
        requires-python = ">=3.13"

        [[package]]
        name = "project"
        version = "0.1.0"
        source = { virtual = "." }
        dependencies = [{ name = "library" }]

        [[package]]
        name = "library"
        version = "1.0.0"
        source = { git = "https://example.com/library.git#80229b0fe798771bae91ac295451c92af535c246" }
        dependencies = [{ name = "ok" }, { name = "wheel-tag-test" }]

        [[package]]
        name = "wheel-tag-test"
        version = "0.1.0"
        source = { git = "https://example.com/library.git?path=wheel_tag_test-0.1.0-py3-none-win_amd64.whl#80229b0fe798771bae91ac295451c92af535c246" }
        wheels = [{ filename = "wheel_tag_test-0.1.0-py3-none-win_amd64.whl", hash = "sha256:59b69570fcaf53d19e9f945fe0e48525da50f52c8f6c01a1b8436d1bcd936388" }]

        [[package]]
        name = "ok"
        version = "1.0.0"
        source = { registry = "links" }
        wheels = [{ path = "ok-1.0.0-py3-none-any.whl" }]
        "#,
    )?;
    let lock_before = context.read_bytes("uv.lock");

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline")
        .arg("--python-platform").arg("linux").arg("--no-build").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    warning: Skipping git source `library` (not materialized into --output-dir)
    warning: Skipping git source `wheel-tag-test` (not materialized into --output-dir)
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert_eq!(context.read_bytes(format!("pkgs/{filename}")), wheel);
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        1
    );
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    Ok(())
}

/// Revision 3 locks need group Python constraints from the available manifest.
#[test]
fn download_legacy_lock_group_python_requirement() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12", "3.13"]);
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    context
        .temp_dir
        .child("ok-1.0.0-py3-none-any.whl")
        .write_binary(&wheel)?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
        [dependency-groups]
        dev = ["ok; python_version >= '3.13'"]
        [tool.uv.dependency-groups]
        dev = { requires-python = ">=3.13" }
        [tool.uv.sources]
        ok = { path = "ok-1.0.0-py3-none-any.whl" }
    "#,
    )?;
    context
        .lock()
        .arg("--python")
        .arg("3.13")
        .arg("--offline")
        .assert()
        .success();
    let mut lock = context.read("uv.lock").parse::<toml_edit::DocumentMut>()?;
    lock["revision"] = toml_edit::value(3);
    if let Some(packages) = lock["package"].as_array_of_tables_mut() {
        for package in packages.iter_mut() {
            package.remove("group-requires-python");
            package.remove("default-groups");
        }
    }
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&lock.to_string())?;
    let before = context.read_bytes("uv.lock");
    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline")
        .arg("--python").arg("3.12").arg("--group").arg("dev").arg("-o").arg("old"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: The requested interpreter resolved to Python 3.12.[X], which is incompatible with the project's Python requirement: `>=3.13` (from `tool.uv.dependency-groups.dev.requires-python`).
    ");
    assert!(!context.temp_dir.child("old").exists());
    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline")
        .arg("--python").arg("3.13").arg("--group").arg("dev").arg("-o").arg("new"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Downloaded 1 artifact (0 already existed) to new
    ");
    assert_eq!(context.read_bytes("new/ok-1.0.0-py3-none-any.whl"), wheel);
    assert_eq!(context.read_bytes("uv.lock"), before);
    let stricter = context.read("uv.lock").replacen(">=3.12", ">=3.14", 1);
    context.temp_dir.child("uv.lock").write_str(&stricter)?;
    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline")
        .arg("--python").arg("3.13").arg("--group").arg("dev").arg("-o").arg("strict"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    error: Python 3.13.[X] does not satisfy the lockfile's Python requirement: >=3.14
    ");
    assert!(!context.temp_dir.child("strict").exists());
    assert_eq!(context.read("uv.lock"), stricter);
    Ok(())
}

/// Invalid partial targets must be rejected even if no interpreter can be discovered.
#[test]
fn download_rejects_impossible_partial_target() {
    let context = uv_test::test_context_with_versions!(&[]);
    uv_snapshot!(context.filters(), context.download().arg("--glibc").arg("2.27")
        .arg("--python").arg(context.temp_dir.child("missing-python").path())
        .arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: unsupported target combination for --platform, --machine and --glibc
    ");
    assert!(!context.temp_dir.child("pkgs").exists());
}

/// Distinct direct URL sdists cannot share one filename in a flat wheelhouse.
#[test]
fn download_rejects_colliding_artifact_filenames() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.13"]);
    context.temp_dir.child("pyproject.toml").write_str(r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = ["basic-package @ https://example.com/first/archive.tar.gz", "other-package @ https://example.com/second/archive.tar.gz"]
    "#)?;
    context.temp_dir.child("uv.lock").write_str(
        r#"
        version = 1
        revision = 3
        requires-python = ">=3.13"
        [[package]]
        name = "basic-package"
        version = "0.1.0"
        source = { url = "https://example.com/first/archive.tar.gz" }
        sdist = { hash = "sha256:af478ff91ec60856c99a540b8df13d756513bebb65bc301fb27e0d1f974532b4" }
        [[package]]
        name = "other-package"
        version = "0.1.0"
        source = { url = "https://example.com/second/archive.tar.gz" }
        sdist = { hash = "sha256:6c80a0a22c4c8540348b377d5cd70645e4d7f29189bbddc3fc250cd1f85c4207" }
        [[package]]
        name = "project"
        version = "0.1.0"
        source = { virtual = "." }
        dependencies = [{ name = "basic-package" }, { name = "other-package" }]
    "#,
    )?;
    let before = context.read_bytes("uv.lock");
    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline")
        .arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    error: multiple selected artifacts have the same output filename: `archive.tar.gz`
    ");
    assert!(!context.temp_dir.child("pkgs").exists());
    assert_eq!(context.read_bytes("uv.lock"), before);
    Ok(())
}

/// Existing artifacts do not require their recorded source to be a usable local path.
#[test]
#[cfg(unix)]
fn download_existing_artifact_skips_foreign_file_url() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    let hash = hex::encode(Sha256::digest(&wheel));
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok==1.0.0"]
    "#,
    )?;
    context.temp_dir.child("uv.lock").write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "ok"
        version = "1.0.0"
        source = {{ registry = "https://pypi.org/simple" }}
        wheels = [{{ url = "file://fileserver/share/ok-1.0.0-py3-none-any.whl", hash = "sha256:{hash}" }}]

        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "ok" }}]
    "#})?;
    let lock_before = context.read_bytes("uv.lock");
    let artifact = context.temp_dir.child("pkgs/ok-1.0.0-py3-none-any.whl");
    artifact.write_binary(&wheel)?;

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 0 artifacts (1 already existed) to pkgs
    ");
    assert_eq!(fs_err::read(artifact.path())?, wheel);
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        1
    );
    assert!(!context.temp_dir.child(".venv").exists());

    fs_err::remove_file(artifact.path())?;
    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: invalid file path in artifact URL: file://fileserver/share/ok-1.0.0-py3-none-any.whl
    ");
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    Ok(())
}

/// Local path wheels use the same destination checks as downloads from file URLs.
#[test]
fn download_local_path_artifact_destination() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    context
        .temp_dir
        .child("ok-1.0.0-py3-none-any.whl")
        .write_binary(&wheel)?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok"]

        [tool.uv.sources]
        ok = { path = "ok-1.0.0-py3-none-any.whl" }
    "#,
    )?;

    uv_snapshot!(context.filters(), context.download().arg("--offline").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    let artifact = context.temp_dir.child("pkgs/ok-1.0.0-py3-none-any.whl");
    assert_eq!(fs_err::read(artifact.path())?, wheel);
    let lock_before = context.read_bytes("uv.lock");

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 0 artifacts (1 already existed) to pkgs
    ");
    assert_eq!(fs_err::read(artifact.path())?, wheel);

    fs_err::remove_file(artifact.path())?;
    artifact.create_dir_all()?;
    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: refusing to overwrite non-file entry at `pkgs/ok-1.0.0-py3-none-any.whl`
    ");
    assert!(artifact.path().is_dir());
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert!(!context.temp_dir.child(".venv").exists());
    Ok(())
}

/// Frozen path wheels must match the hash written when the project was locked.
#[test]
fn download_local_path_checks_locked_hashes() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    let source = context.temp_dir.child("ok-1.0.0-py3-none-any.whl");
    source.write_binary(&wheel)?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok"]

        [tool.uv.sources]
        ok = { path = "ok-1.0.0-py3-none-any.whl" }
    "#,
    )?;
    context.lock().arg("--offline").assert().success();
    let before = context.read_bytes("uv.lock");
    let url = SafeUrl::from_file_path(source.path())
        .map_err(|()| anyhow::anyhow!("invalid fixture path"))?;
    let mut filters = vec![(escape(url.as_str()), "[WHEEL-URL]".to_owned())];
    filters.extend(
        context
            .filters()
            .into_iter()
            .map(|(pattern, replacement)| (pattern.to_owned(), replacement.to_owned())),
    );
    source.write_binary(b"tampered")?;

    uv_snapshot!(filters, context.download().arg("--frozen").arg("--offline").arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: hash mismatch for `[WHEEL-URL]`:
             expected sha256: 79f0b33e6ce1e09eaa1784c8eee275dfe84d215d9c65c652f07c18e85fdaac5f
             actual   sha256: d121be3103007b41edf96f8262925f8c7d61894afe9a041843b631f69445bc57
    ");
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    assert_eq!(context.read_bytes("uv.lock"), before);
    Ok(())
}

/// A second writer can publish the same filename while the HTTP request is in flight.
#[tokio::test]
async fn download_preserves_concurrent_artifact() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let server = MockServer::start().await;
    let filename = "ok-1.0.0-py3-none-any.whl";
    let wheel = fs_err::read(context.workspace_root.join("test/links").join(filename))?;
    let hash = hex::encode(Sha256::digest(&wheel));
    let url = format!("{}/{filename}", server.uri());
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok"]
        "#,
    )?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "ok" }}]

        [[package]]
        name = "ok"
        version = "1.0.0"
        source = {{ registry = "https://pypi.org/simple" }}
        wheels = [{{ url = "{url}", hash = "sha256:{hash}" }}]
    "#})?;
    let destination = context.temp_dir.join("pkgs").join(filename);
    Mock::given(method("GET"))
        .and(path(format!("/{filename}")))
        .respond_with(move |_: &wiremock::Request| {
            fs_err::write(&destination, b"first writer").expect("failed to publish artifact");
            ResponseTemplate::new(200).set_body_bytes(wheel.clone())
        })
        .expect(1)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 0 artifacts (1 already existed) to pkgs
    ");
    assert_eq!(
        context.read_bytes(format!("pkgs/{filename}")),
        b"first writer"
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        1
    );
    Ok(())
}

/// A truncated body must restart the raw download with a fresh file and hash state.
#[test]
fn download_retries_truncated_body() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]).with_fast_http_retry();
    let wheel = Bytes::from(fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?);
    let hash = hex::encode(Sha256::digest(&wheel));
    let requests = Arc::new(AtomicUsize::new(0));
    let (server, _guard) = super::network::streaming_server({
        let requests = Arc::clone(&requests);
        let wheel = wheel.clone();
        move |request| {
            assert_eq!(request.uri().path(), "/ok-1.0.0-py3-none-any.whl");
            let body = if requests.fetch_add(1, Ordering::Relaxed) == 0 {
                super::network::delayed_body(
                    wheel.slice(..wheel.len() / 2),
                    Duration::from_millis(50),
                )
            } else {
                http_body_util::Full::new(wheel.clone()).boxed()
            };
            hyper::Response::builder()
                .header(http::header::CONTENT_LENGTH, wheel.len())
                .body(body)
        }
    });
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok @ {server}/ok-1.0.0-py3-none-any.whl"]
    "#})?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "ok"
        version = "1.0.0"
        source = {{ url = "{server}/ok-1.0.0-py3-none-any.whl" }}
        wheels = [{{ url = "{server}/ok-1.0.0-py3-none-any.whl", hash = "sha256:{hash}" }}]

        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "ok" }}]
    "#})?;
    let lock_before = context.read_bytes("uv.lock");

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert_eq!(requests.load(Ordering::Relaxed), 2);
    assert_eq!(context.read_bytes("pkgs/ok-1.0.0-py3-none-any.whl"), wheel);
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        1
    );
    Ok(())
}

/// Middleware retries consume the same budget as retries of a truncated response body.
#[test]
fn download_body_retry_respects_request_retry_budget() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]).with_fast_http_retry();
    let wheel = Bytes::from(fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?);
    let hash = hex::encode(Sha256::digest(&wheel));
    let requests = Arc::new(AtomicUsize::new(0));
    let (server, _guard) = super::network::streaming_server({
        let requests = Arc::clone(&requests);
        let wheel = wheel.clone();
        move |request| {
            assert_eq!(request.uri().path(), "/ok-1.0.0-py3-none-any.whl");
            if requests.fetch_add(1, Ordering::Relaxed) == 0 {
                return hyper::Response::builder()
                    .status(http::StatusCode::SERVICE_UNAVAILABLE)
                    .body(http_body_util::Empty::new().boxed());
            }
            hyper::Response::builder()
                .header(http::header::CONTENT_LENGTH, wheel.len())
                .body(super::network::delayed_body(
                    wheel.slice(..wheel.len() / 2),
                    Duration::from_millis(50),
                ))
        }
    });
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok @ {server}/ok-1.0.0-py3-none-any.whl"]
    "#})?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "ok"
        version = "1.0.0"
        source = {{ url = "{server}/ok-1.0.0-py3-none-any.whl" }}
        wheels = [{{ url = "{server}/ok-1.0.0-py3-none-any.whl", hash = "sha256:{hash}" }}]

        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "ok" }}]
    "#})?;
    let lock_before = context.read_bytes("uv.lock");

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: failed to read body of `http://[LOCALHOST]/ok-1.0.0-py3-none-any.whl`: error decoding response body
    ");
    assert_eq!(requests.load(Ordering::Relaxed), 2);
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    Ok(())
}

/// A body restart can exhaust the budget before the middleware sees a retriable status.
#[test]
fn download_request_retry_respects_body_retry_budget() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]).with_fast_http_retry();
    let wheel = Bytes::from(fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?);
    let hash = hex::encode(Sha256::digest(&wheel));
    let requests = Arc::new(AtomicUsize::new(0));
    let (server, _guard) = super::network::streaming_server({
        let requests = Arc::clone(&requests);
        let wheel = wheel.clone();
        move |request| {
            assert_eq!(request.uri().path(), "/ok-1.0.0-py3-none-any.whl");
            match requests.fetch_add(1, Ordering::Relaxed) {
                0 => hyper::Response::builder()
                    .header(http::header::CONTENT_LENGTH, wheel.len())
                    .body(super::network::delayed_body(
                        wheel.slice(..wheel.len() / 2),
                        Duration::from_millis(50),
                    )),
                1 => hyper::Response::builder()
                    .status(http::StatusCode::SERVICE_UNAVAILABLE)
                    .body(http_body_util::Empty::new().boxed()),
                _ => hyper::Response::builder()
                    .body(http_body_util::Full::new(wheel.clone()).boxed()),
            }
        }
    });
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok @ {server}/ok-1.0.0-py3-none-any.whl"]
    "#})?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "ok"
        version = "1.0.0"
        source = {{ url = "{server}/ok-1.0.0-py3-none-any.whl" }}
        wheels = [{{ url = "{server}/ok-1.0.0-py3-none-any.whl", hash = "sha256:{hash}" }}]

        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "ok" }}]
    "#})?;
    let lock_before = context.read_bytes("uv.lock");

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: failed to fetch `http://[LOCALHOST]/ok-1.0.0-py3-none-any.whl`: HTTP 503 Service Unavailable
    ");
    assert_eq!(requests.load(Ordering::Relaxed), 2);
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    Ok(())
}

/// Shared group arguments retain environment exclusions and explicit CLI precedence.
#[test]
fn download_shared_dependency_groups() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.13"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = []

        [dependency-groups]
        dev = ["ok==1.0.0"]
        qa = ["basic-package==0.1.0"]
    "#,
    )?;
    let links = context.workspace_root.join("test/links");

    uv_snapshot!(context.filters(), context.download()
        .arg("--no-index").arg("--find-links").arg(&links)
        .arg("-o").arg("excluded").env(EnvVars::UV_NO_GROUP, "dev"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Resolved 3 packages in [TIME]
    Downloaded 0 artifacts (0 already existed) to excluded
    ");
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("excluded").path())?.count(),
        0
    );

    uv_snapshot!(context.filters(), context.download().arg("--frozen")
        .arg("--all-groups").arg("--no-group").arg("qa")
        .arg("-o").arg("override").env(EnvVars::UV_NO_GROUP, "dev"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Downloaded 1 artifact (0 already existed) to override
    ");
    assert_eq!(
        context.read_bytes("override/ok-1.0.0-py3-none-any.whl"),
        fs_err::read(links.join("ok-1.0.0-py3-none-any.whl"))?
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("override").path())?.count(),
        1
    );

    uv_snapshot!(context.filters(), context.download().arg("--frozen")
        .arg("--only-group").arg("qa").arg("-o").arg("only"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Downloaded 1 artifact (0 already existed) to only
    ");
    assert_eq!(
        context.read_bytes("only/basic_package-0.1.0-py3-none-any.whl"),
        fs_err::read(links.join("basic_package-0.1.0-py3-none-any.whl"))?
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("only").path())?.count(),
        1
    );
    Ok(())
}

/// Switching proxies must download the locked wheel even when neither proxy serves a listing.
#[tokio::test]
async fn download_proxy_switch_preserves_locked_wheel() -> Result<()> {
    let origin = MockServer::start().await;
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_HTTP_RETRIES, "0");
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0-py3-none-any.whl"),
    )?;
    let hash = hex::encode(Sha256::digest(&wheel));
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [[tool.uv.index]]
        name = "upstream"
        url = "{origin}/simple/"
        artifact-base-url = "{origin}/packages/"
        default = true
    "#, origin = origin.uri()})?;
    context.temp_dir.child("uv.lock").write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "basic-package"
        version = "0.1.0"
        source = {{ registry = "{origin}/simple/" }}
        wheels = [{{ url = "{origin}/packages/basic_package-0.1.0-py3-none-any.whl", hash = "sha256:{hash}" }}]

        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "basic-package" }}]

        [package.metadata]
        requires-dist = [{{ name = "basic-package", specifier = "==0.1.0" }}]
    "#, origin = origin.uri()})?;
    let lock_before = context.read_bytes("uv.lock");
    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl"))
        .and(basic_auth("user", "secret"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel.clone()))
        .expect(1)
        .mount(&first)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel.clone()))
        .expect(1)
        .mount(&second)
        .await;

    uv_snapshot!(context.filters(), context.download()
        .arg("--frozen").arg("-o").arg("first")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror={}/simple/", first.uri()))
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "upstream")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", first.uri()))
        .env(EnvVars::index_username("MIRROR"), "user")
        .env(EnvVars::index_password("MIRROR"), "secret"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 1 artifact (0 already existed) to first
    ");
    assert_eq!(
        context.read_bytes("first/basic_package-0.1.0-py3-none-any.whl"),
        wheel
    );
    assert_eq!(context.read_bytes("uv.lock"), lock_before);

    let context = context.with_cache_dir("second-cache");
    uv_snapshot!(context.filters(), context.download()
        .arg("--frozen").arg("-o").arg("second")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror={}/simple/", second.uri()))
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "upstream")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", second.uri())), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 1 artifact (0 already existed) to second
    ");
    assert_eq!(
        context.read_bytes("second/basic_package-0.1.0-py3-none-any.whl"),
        wheel
    );
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert!(
        origin
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    assert_eq!(
        first
            .received_requests()
            .await
            .map(|requests| requests.len()),
        Some(1)
    );
    assert_eq!(
        second
            .received_requests()
            .await
            .map(|requests| requests.len()),
        Some(1)
    );
    assert!(!context.temp_dir.child(".venv").exists());
    Ok(())
}

/// Selected dependency groups contribute Python requirements before marker evaluation.
#[test]
fn download_respects_group_python_requirement() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12", "3.13"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []

        [dependency-groups]
        dev = ["iniconfig==2.0.0; python_version >= '3.13'"]

        [tool.uv.dependency-groups]
        dev = { requires-python = ">=3.13" }
        "#,
    )?;

    uv_snapshot!(context.filters(), context.download().arg("--python").arg("3.12").arg("--group").arg("dev").arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: The requested interpreter resolved to Python 3.12.[X], which is incompatible with the project's Python requirement: `>=3.13` (from `tool.uv.dependency-groups.dev.requires-python`).
    ");
    assert!(!context.temp_dir.child("pkgs").exists());
    assert!(!context.temp_dir.child("uv.lock").exists());

    uv_snapshot!(context.filters(), context.download().arg("--python").arg("3.13").arg("--group").arg("dev").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert!(
        context
            .temp_dir
            .child("pkgs/iniconfig-2.0.0-py3-none-any.whl")
            .exists()
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        1
    );
    assert!(!context.temp_dir.child(".venv").exists());
    Ok(())
}

/// Frozen downloads use the group requirements recorded in the lockfile.
#[test]
fn download_frozen_respects_group_python_requirement() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12", "3.13"]);
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []

        [dependency-groups]
        dev = ["iniconfig==2.0.0; python_version >= '3.13'"]

        [tool.uv.dependency-groups]
        dev = { requires-python = ">=3.13" }
        "#,
    )?;
    context
        .lock()
        .arg("--python")
        .arg("3.13")
        .assert()
        .success();
    let lock_before = fs_err::read(context.temp_dir.child("uv.lock"))?;
    pyproject.write_str(&fs_err::read_to_string(pyproject.path())?.replace(
        "dev = { requires-python = \">=3.13\" }",
        "dev = { requires-python = \">=3.12\" }",
    ))?;

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--python").arg("3.12").arg("--group").arg("dev").arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: The requested interpreter resolved to Python 3.12.[X], which is incompatible with the project's Python requirement: `>=3.13` (from `project:dev` in `uv.lock`).
    ");
    assert!(!context.temp_dir.child("pkgs").exists());
    assert_eq!(
        fs_err::read(context.temp_dir.child("uv.lock"))?,
        lock_before
    );

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--python").arg("3.13").arg("--group").arg("dev").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert!(
        context
            .temp_dir
            .child("pkgs/iniconfig-2.0.0-py3-none-any.whl")
            .exists()
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        1
    );
    assert_eq!(
        fs_err::read(context.temp_dir.child("uv.lock"))?,
        lock_before
    );
    assert!(!context.temp_dir.child(".venv").exists());
    Ok(())
}

#[test]
fn download_excluded_group_does_not_constrain_python() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []

        [dependency-groups]
        dev = ["iniconfig==2.0.0; python_version >= '3.13'"]

        [tool.uv.dependency-groups]
        dev = { requires-python = ">=3.13" }
        "#,
    )?;

    uv_snapshot!(context.filters(), context.download().arg("--python").arg("3.12").arg("--no-dev").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 2 packages in [TIME]
    Downloaded 0 artifacts (0 already existed) to pkgs
    ");
    assert!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?
            .next()
            .is_none()
    );
    assert!(!context.temp_dir.child(".venv").exists());
    Ok(())
}

#[test]
fn download_local_find_links_wheel() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.13"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = ["basic-package==0.1.0"]
        "#,
    )?;
    let links = context.workspace_root.join("test/links");

    uv_snapshot!(context.filters(), context.download().arg("--no-index").arg("--find-links").arg(&links).arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    let wheel = "basic_package-0.1.0-py3-none-any.whl";
    assert_eq!(
        fs_err::read(context.temp_dir.child("pkgs").child(wheel))?,
        fs_err::read(links.join(wheel))?,
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        1
    );

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("--no-index").arg("--find-links").arg(&links).arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Downloaded 0 artifacts (1 already existed) to pkgs
    ");
    assert_eq!(
        fs_err::read(context.temp_dir.child("pkgs").child(wheel))?,
        fs_err::read(links.join(wheel))?,
    );
    assert!(!context.temp_dir.child(".venv").exists());
    Ok(())
}

#[test]
fn download_local_find_links_sdist() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.13"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = ["basic-package==0.1.0"]
        "#,
    )?;
    let links = context.workspace_root.join("test/links");

    uv_snapshot!(context.filters(), context.download().arg("--no-binary").arg("--no-index").arg("--find-links").arg(&links).arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    let sdist = "basic_package-0.1.0.tar.gz";
    assert_eq!(
        fs_err::read(context.temp_dir.child("pkgs").child(sdist))?,
        fs_err::read(links.join(sdist))?,
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        1
    );
    assert!(!context.temp_dir.child(".venv").exists());
    Ok(())
}

#[test]
fn download_basic_native_platform() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]
        "#,
    )?;

    let out = context.temp_dir.child("pkgs");

    uv_snapshot!(context.filters(), context.download().arg("-o").arg(out.path()), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to [TEMP_DIR]/pkgs
    ");

    // The wheel should have been materialized.
    let entries: Vec<String> = fs_err::read_dir(out.path())?
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.file_name().into_string().unwrap_or_default())
        .collect();
    assert!(
        entries.iter().any(|name| {
            name.starts_with("iniconfig-")
                && std::path::Path::new(name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("whl"))
        }),
        "expected an iniconfig wheel in {:?}, got {:?}",
        out.path(),
        entries,
    );

    // No venv should have been created under the project.
    assert!(!context.temp_dir.child(".venv").exists());

    Ok(())
}

#[tokio::test]
async fn download_reports_starting_downloads() -> Result<()> {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let context = uv_test::test_context_with_versions!(&["3.13"]);
    let server = MockServer::start().await;

    let wheel_bytes = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0-py3-none-any.whl"),
    )?;
    let wheel_sha = {
        let mut hasher = Sha256::new();
        hasher.update(&wheel_bytes);
        hex::encode(hasher.finalize())
    };

    let wheel_url = format!(
        "{}/files/basic_package-0.1.0-py3-none-any.whl",
        server.uri()
    );

    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel_bytes))
        .mount(&server)
        .await;

    let other_wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    let other_hash = hex::encode(Sha256::digest(&other_wheel));
    let other_url = format!("{}/files/ok-1.0.0-py3-none-any.whl", server.uri());
    Mock::given(method("GET"))
        .and(path("/files/ok-1.0.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(other_wheel))
        .mount(&server)
        .await;

    let pyproject_toml = context.temp_dir.child("pyproject.toml");
    pyproject_toml.write_str(&format!(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = [
            "basic-package @ {wheel_url}#sha256={wheel_sha}",
            "ok @ {other_url}#sha256={other_hash}",
        ]
        "#,
    ))?;

    let out = context.temp_dir.child("pkgs");
    let mut filters = context.filters();
    filters.push((r"(?m)^WARN Range requests not supported[^\n]*\n", ""));

    uv_snapshot!(
        filters,
        context
            .download()
            .env(EnvVars::UV_CONCURRENT_DOWNLOADS, "1")
            .env_remove(EnvVars::UV_INTERNAL__TEST_NO_CLI_PROGRESS)
            .arg("-o")
            .arg(out.path()),
        @r"
        exit_code: 0 (success)
        ----- stderr -----
        Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
        Resolved 3 packages in [TIME]
        Starting downloads...
        Downloaded 2 artifacts (0 already existed) to [TEMP_DIR]/pkgs
        "
    );

    Ok(())
}

#[test]
fn download_glibc_on_non_linux_errors() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
        "#,
    )?;

    uv_snapshot!(
        context.filters(),
        context
            .download()
            .arg("--platform")
            .arg("windows")
            .arg("--glibc")
            .arg("2.28")
            .arg("--python")
            .arg(context.temp_dir.child("missing-python").path())
            .arg("-o")
            .arg(context.temp_dir.child("out").path()),
        @r"
        exit_code: 2 (failure)
        ----- stderr -----
        error: --glibc is only valid with --platform=linux
        "
    );
    Ok(())
}

#[test]
fn download_rejects_unknown_machine() {
    let context = uv_test::test_context_with_versions!(&["3.12"]);

    uv_snapshot!(context.filters(), context.download().arg("--machine").arg("invalid").arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: invalid --machine: Unknown architecture: invalid
    ");
    assert!(!context.temp_dir.child("pkgs").exists());
}

#[test]
fn download_rejects_unknown_implementation() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
        "#,
    )?;

    uv_snapshot!(
        context.filters(),
        context
            .download()
            .arg("--implementation")
            .arg("invalid")
            .arg("-o")
            .arg(context.temp_dir.child("out").path()),
        @r"
        exit_code: 2 (failure)
        ----- stderr -----
        error: invalid value 'invalid' for '--implementation <IMPLEMENTATION>': Unknown Python implementation `invalid`

        For more information, try '--help'.
        "
    );
    Ok(())
}

#[test]
fn download_linux_aarch64_manylinux_2_28() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["charset-normalizer==3.3.2"]

        [tool.uv]
        environments = [
            "sys_platform == 'linux' and platform_machine == 'aarch64' and platform_python_implementation == 'CPython'",
        ]
        "#,
    )?;

    let out = context.temp_dir.child("pkgs");

    context
        .download()
        .arg("--platform")
        .arg("linux")
        .arg("--machine")
        .arg("aarch64")
        .arg("--glibc")
        .arg("2.28")
        .arg("-o")
        .arg(out.path())
        .assert()
        .success();

    let filename =
        "charset_normalizer-3.3.2-cp312-cp312-manylinux_2_17_aarch64.manylinux2014_aarch64.whl";
    let expected = fs_err::read(out.child(filename).path())?;
    assert_eq!(fs_err::read_dir(out.path())?.count(), 1);
    let lock_before = context.read_bytes("uv.lock");

    uv_snapshot!(context.filters(), context.download().arg("--frozen")
        .arg("--python-platform").arg("aarch64-manylinux_2_28")
        .arg("-o").arg("explicit"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 1 artifact (0 already existed) to explicit
    ");
    assert_eq!(context.read_bytes(format!("explicit/{filename}")), expected);
    assert_eq!(context.read_bytes("uv.lock"), lock_before);

    uv_snapshot!(context.filters(), context.download().arg("--frozen")
        .arg("--python-platform").arg("aarch64-manylinux_2_28")
        .arg("--platform").arg("ignored")
        .arg("--machine").arg("wasm32").arg("--glibc").arg("ignored")
        .arg("-o").arg("override"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 1 artifact (0 already existed) to override
    ");
    assert_eq!(context.read_bytes(format!("override/{filename}")), expected);
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    Ok(())
}

#[test]
fn download_reruns_are_idempotent() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]
        "#,
    )?;

    let out = context.temp_dir.child("pkgs");

    context
        .download()
        .arg("-o")
        .arg(out.path())
        .assert()
        .success();

    // Second run should report 0 written and 1 already-existed.
    uv_snapshot!(
        context.filters(),
        context.download().arg("-o").arg(out.path()),
        @r"
        exit_code: 0 (success)
        ----- stderr -----
        Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
        Resolved 2 packages in [TIME]
        Downloaded 0 artifacts (1 already existed) to [TEMP_DIR]/pkgs
        "
    );
    Ok(())
}

#[test]
fn download_workspace_member_skipped_with_warning() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);

    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "root"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["child", "iniconfig"]

        [tool.uv.workspace]
        members = ["child"]

        [tool.uv.sources]
        child = { workspace = true }
        "#,
    )?;

    context.temp_dir.child("child/pyproject.toml").write_str(
        r#"
        [project]
        name = "child"
        version = "0.1.0"
        requires-python = ">=3.12"

        [build-system]
        requires = ["hatchling"]
        build-backend = "hatchling.build"
        "#,
    )?;

    let out = context.temp_dir.child("pkgs");

    let assert = context
        .download()
        .arg("-o")
        .arg(out.path())
        .assert()
        .success();

    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert!(
        stderr.contains("Skipping local/editable source `child`"),
        "expected `child` skip warning, got stderr:\n{stderr}"
    );

    let mut entries: Vec<String> = fs_err::read_dir(out.path())?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().into_string().unwrap_or_default())
        .collect();
    entries.sort();
    assert!(
        !entries.iter().any(|name| name.starts_with("child-")),
        "child wheel should NOT have been downloaded: {entries:?}"
    );
    assert!(
        entries.iter().any(|name| name.starts_with("iniconfig-")),
        "iniconfig wheel missing: {entries:?}"
    );
    Ok(())
}

#[test]
fn download_locked_fails_on_mismatch() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let pyproject = context.temp_dir.child("pyproject.toml");
    pyproject.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig==2.0.0"]
        "#,
    )?;

    // Generate the initial lockfile.
    context.lock().assert().success();
    let lock_before = context.read_bytes("uv.lock");

    // Mutate the requirements.
    pyproject.write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig==1.1.1"]
        "#,
    )?;

    uv_snapshot!(
        context.filters(),
        context
            .download()
            .arg("--locked")
            .arg("--quiet")
            .arg("-o").arg(context.temp_dir.child("out").path()),
        @r"
        exit_code: 1 (failure)
        ----- stderr -----
        error: The lockfile at `uv.lock` needs to be updated, but `--locked` was provided.
          cause: Requirements for `project==0.1.0` changed from `iniconfig==2` to `iniconfig==1.1.1`

        hint: To update the lockfile, run `uv lock`.
        "
    );
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert!(!context.temp_dir.child("out").exists());
    Ok(())
}

#[test]
fn download_platform_not_in_environments() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]

        [tool.uv]
        environments = [
            "sys_platform == 'linux' and platform_machine == 'x86_64' and platform_python_implementation == 'CPython'",
        ]
        "#,
    )?;

    uv_snapshot!(
        context.filters(),
        context
            .download()
            .arg("--platform").arg("linux")
            .arg("--machine").arg("aarch64")
            .arg("-o").arg(context.temp_dir.child("out").path()),
        @r"
        exit_code: 2 (failure)
        ----- stderr -----
        Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
        Resolved 2 packages in [TIME]
        error: target platform not listed in `tool.uv.environments`; add this environment to `tool.uv.environments` to support cross-platform downloads
        "
    );
    Ok(())
}

#[test]
fn download_wheel_hash_matches_lockfile() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]
        "#,
    )?;

    let out = context.temp_dir.child("pkgs");
    context
        .download()
        .arg("-o")
        .arg(out.path())
        .assert()
        .success();

    // Read the recorded hash from uv.lock — look for the wheel entry (contains ".whl").
    let lock_contents = fs_err::read_to_string(context.temp_dir.child("uv.lock").path())?;
    let recorded_sha = lock_contents
        .lines()
        .filter(|line| line.contains(".whl"))
        .find_map(|line| {
            line.split("hash = \"sha256:")
                .nth(1)
                .and_then(|tail| tail.split('"').next().map(str::to_owned))
        })
        .ok_or_else(|| {
            anyhow::anyhow!("failed to find wheel sha256 in uv.lock:\n{lock_contents}")
        })?;

    // Find the iniconfig wheel in out-dir and hash it.
    let wheel = fs_err::read_dir(out.path())?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("iniconfig-")
                        && std::path::Path::new(name)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("whl"))
                })
        })
        .ok_or_else(|| anyhow::anyhow!("no iniconfig wheel in {:?}", out.path()))?;

    let bytes = fs_err::read(&wheel)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let actual = hex::encode(hasher.finalize());

    assert_eq!(
        actual, recorded_sha,
        "downloaded wheel sha must match uv.lock"
    );
    Ok(())
}

#[test]
fn download_no_binary_produces_sdist_only() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]
        "#,
    )?;

    let out = context.temp_dir.child("pkgs");
    context
        .download()
        .arg("--no-binary")
        .arg("-o")
        .arg(out.path())
        .assert()
        .success();

    let names: Vec<String> = fs_err::read_dir(out.path())?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().into_string().unwrap_or_default())
        .collect();

    assert!(
        names.iter().any(|n| {
            n.starts_with("iniconfig-")
                && (n.ends_with(".tar.gz")
                    || std::path::Path::new(n)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip")))
        }),
        "expected iniconfig sdist in {names:?}",
    );
    assert!(
        !names.iter().any(|n| {
            n.starts_with("iniconfig-")
                && std::path::Path::new(n)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("whl"))
        }),
        "no .whl should be produced when --no-binary=:all: is set, got {names:?}",
    );
    Ok(())
}

#[tokio::test]
async fn download_direct_url_wheel_hash_matches_lockfile() -> Result<()> {
    // Direct URL dependencies have their hashes recorded only in the lock, not on the
    // registry File. This test exercises the path where `resolution.hashes()` supplies
    // the per-dist hashes for a DirectUrl wheel.
    //
    // We serve a local wheel fixture through wiremock so the test stays hermetic; a
    // prior iteration hit files.pythonhosted.org directly, which was a source of
    // flakiness and an external dependency.
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let context = uv_test::test_context_with_versions!(&["3.13"]);
    let server = MockServer::start().await;
    let proxy = MockServer::start().await;
    let context = context
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(
            EnvVars::UV_PROXY_INDEX,
            format!("mirror={}/simple/", proxy.uri()),
        )
        .with_env(
            EnvVars::proxy_index_proxy_for("MIRROR"),
            "https://pypi.org/simple/",
        )
        .with_env(
            EnvVars::proxy_index_artifact_base_url("MIRROR"),
            format!("{}/files/", proxy.uri()),
        );

    let wheel_bytes = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0-py3-none-any.whl"),
    )?;
    let wheel_sha = {
        let mut hasher = Sha256::new();
        hasher.update(&wheel_bytes);
        hex::encode(hasher.finalize())
    };

    let wheel_url = format!(
        "{}/files/basic_package-0.1.0-py3-none-any.whl",
        server.uri()
    );

    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel_bytes))
        .mount(&server)
        .await;

    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&format!(
            r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = ["basic-package @ {wheel_url}#sha256={wheel_sha}"]
        "#,
        ))?;

    let out = context.temp_dir.child("pkgs");
    context
        .download()
        .arg("-o")
        .arg(out.path())
        .assert()
        .success();

    let wheel = fs_err::read_dir(out.path())?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("basic_package-"))
        })
        .ok_or_else(|| anyhow::anyhow!("no basic_package wheel in {:?}", out.path()))?;

    let bytes = fs_err::read(&wheel)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let actual = hex::encode(hasher.finalize());

    assert_eq!(
        actual, wheel_sha,
        "direct-URL wheel bytes must match the SHA advertised in the `url` fragment",
    );
    assert!(
        proxy
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    Ok(())
}

#[test]
fn download_trusts_existing_wheel_without_rehashing() -> Result<()> {
    // A rerun trusts a regular file already in the output directory, even if it was modified.
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]
        "#,
    )?;

    let out = context.temp_dir.child("pkgs");
    context
        .download()
        .arg("-o")
        .arg(out.path())
        .assert()
        .success();

    // Tamper with the iniconfig wheel in place.
    let wheel = fs_err::read_dir(out.path())?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("iniconfig-")
                        && std::path::Path::new(name)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("whl"))
                })
        })
        .ok_or_else(|| anyhow::anyhow!("no iniconfig wheel in {:?}", out.path()))?;
    let tampered = b"not a real wheel";
    fs_err::write(&wheel, tampered)?;

    uv_snapshot!(
        context.filters(),
        context.download().arg("--frozen").arg("-o").arg(out.path()),
        @r"
        exit_code: 0 (success)
        ----- stderr -----
        Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
        Downloaded 0 artifacts (1 already existed) to [TEMP_DIR]/pkgs
        "
    );

    // The tampered bytes are still on disk — the rerun did not overwrite them.
    let after = fs_err::read(&wheel)?;
    assert_eq!(
        after, tampered,
        "tampered wheel was unexpectedly overwritten"
    );
    Ok(())
}

#[test]
fn download_rejects_unknown_extra() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]
        "#,
    )?;

    let assert = context
        .download()
        .arg("--extra")
        .arg("nope")
        .arg("-o")
        .arg(context.temp_dir.child("pkgs").path())
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert!(
        stderr.to_ascii_lowercase().contains("nope")
            && stderr.to_ascii_lowercase().contains("extra"),
        "expected unknown-extra error, got stderr:\n{stderr}"
    );
    Ok(())
}

#[test]
fn download_rejects_unknown_group() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig"]
        "#,
    )?;

    let assert = context
        .download()
        .arg("--group")
        .arg("nope")
        .arg("-o")
        .arg(context.temp_dir.child("pkgs").path())
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert!(
        stderr.to_ascii_lowercase().contains("nope")
            && (stderr.to_ascii_lowercase().contains("group")
                || stderr.to_ascii_lowercase().contains("dependency-group")),
        "expected unknown-group error, got stderr:\n{stderr}"
    );
    Ok(())
}

#[tokio::test]
async fn download_proxy_unauthorized() -> Result<()> {
    let origin = MockServer::start().await;
    let proxy = MockServer::start().await;
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_HTTP_RETRIES, "0");
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0-py3-none-any.whl"),
    )?;
    let hash = hex::encode(Sha256::digest(&wheel));
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [[tool.uv.index]]
        name = "upstream"
        url = "{origin}/simple/"
        artifact-base-url = "{origin}/packages/"
        default = true
    "#, origin = origin.uri()})?;
    context.temp_dir.child("uv.lock").write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "basic-package"
        version = "0.1.0"
        source = {{ registry = "{origin}/simple/" }}
        wheels = [{{ url = "{origin}/packages/basic_package-0.1.0-py3-none-any.whl", hash = "sha256:{hash}" }}]

        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "basic-package" }}]

        [package.metadata]
        requires-dist = [{{ name = "basic-package", specifier = "==0.1.0" }}]
    "#, origin = origin.uri()})?;
    let lock_before = context.read_bytes("uv.lock");
    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&proxy)
        .await;
    let mut filters = vec![
        (escape(&proxy.uri()), "[PROXY]".to_owned()),
        (escape(&origin.uri()), "[ORIGIN]".to_owned()),
    ];
    filters.extend(
        context
            .filters()
            .into_iter()
            .map(|(pattern, replacement)| (pattern.to_owned(), replacement.to_owned())),
    );
    uv_snapshot!(filters, context.download()
        .arg("--frozen").arg("-o").arg("pkgs")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror={}/simple/", proxy.uri()))
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "upstream")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", proxy.uri())), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: failed to fetch `[PROXY]/files/basic_package-0.1.0-py3-none-any.whl`: HTTP 401 Unauthorized
    ");
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert!(
        origin
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    assert_eq!(
        proxy
            .received_requests()
            .await
            .map(|requests| requests.len()),
        Some(1)
    );
    Ok(())
}

#[tokio::test]
async fn download_proxy_forbidden() -> Result<()> {
    let origin = MockServer::start().await;
    let proxy = MockServer::start().await;
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_HTTP_RETRIES, "0");
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0-py3-none-any.whl"),
    )?;
    let hash = hex::encode(Sha256::digest(&wheel));
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [[tool.uv.index]]
        name = "upstream"
        url = "{origin}/simple/"
        artifact-base-url = "{origin}/packages/"
        default = true
    "#, origin = origin.uri()})?;
    context.temp_dir.child("uv.lock").write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "basic-package"
        version = "0.1.0"
        source = {{ registry = "{origin}/simple/" }}
        wheels = [{{ url = "{origin}/packages/basic_package-0.1.0-py3-none-any.whl", hash = "sha256:{hash}" }}]

        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "basic-package" }}]

        [package.metadata]
        requires-dist = [{{ name = "basic-package", specifier = "==0.1.0" }}]
    "#, origin = origin.uri()})?;
    let lock_before = context.read_bytes("uv.lock");
    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&proxy)
        .await;
    let mut filters = vec![
        (escape(&proxy.uri()), "[PROXY]".to_owned()),
        (escape(&origin.uri()), "[ORIGIN]".to_owned()),
    ];
    filters.extend(
        context
            .filters()
            .into_iter()
            .map(|(pattern, replacement)| (pattern.to_owned(), replacement.to_owned())),
    );
    uv_snapshot!(filters, context.download()
        .arg("--frozen").arg("-o").arg("pkgs")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror={}/simple/", proxy.uri()))
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "upstream")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", proxy.uri())), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: failed to fetch `[PROXY]/files/basic_package-0.1.0-py3-none-any.whl`: HTTP 403 Forbidden
    ");
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert!(
        origin
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    assert_eq!(
        proxy
            .received_requests()
            .await
            .map(|requests| requests.len()),
        Some(1)
    );
    Ok(())
}

#[tokio::test]
async fn download_proxy_missing_file() -> Result<()> {
    let origin = MockServer::start().await;
    let proxy = MockServer::start().await;
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_HTTP_RETRIES, "0");
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0-py3-none-any.whl"),
    )?;
    let hash = hex::encode(Sha256::digest(&wheel));
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [[tool.uv.index]]
        name = "upstream"
        url = "{origin}/simple/"
        artifact-base-url = "{origin}/packages/"
        default = true
    "#, origin = origin.uri()})?;
    context.temp_dir.child("uv.lock").write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "basic-package"
        version = "0.1.0"
        source = {{ registry = "{origin}/simple/" }}
        wheels = [{{ url = "{origin}/packages/basic_package-0.1.0-py3-none-any.whl", hash = "sha256:{hash}" }}]

        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "basic-package" }}]

        [package.metadata]
        requires-dist = [{{ name = "basic-package", specifier = "==0.1.0" }}]
    "#, origin = origin.uri()})?;
    let lock_before = context.read_bytes("uv.lock");
    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&proxy)
        .await;
    let mut filters = vec![
        (escape(&proxy.uri()), "[PROXY]".to_owned()),
        (escape(&origin.uri()), "[ORIGIN]".to_owned()),
    ];
    filters.extend(
        context
            .filters()
            .into_iter()
            .map(|(pattern, replacement)| (pattern.to_owned(), replacement.to_owned())),
    );
    uv_snapshot!(filters, context.download()
        .arg("--frozen").arg("-o").arg("pkgs")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror={}/simple/", proxy.uri()))
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "upstream")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", proxy.uri())), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: failed to fetch `[PROXY]/files/basic_package-0.1.0-py3-none-any.whl`: HTTP 404 Not Found
    ");
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert!(
        origin
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    assert_eq!(
        proxy
            .received_requests()
            .await
            .map(|requests| requests.len()),
        Some(1)
    );
    Ok(())
}

#[tokio::test]
async fn download_proxy_hash_mismatch() -> Result<()> {
    let origin = MockServer::start().await;
    let proxy = MockServer::start().await;
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_fast_http_retry();
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0-py3-none-any.whl"),
    )?;
    let hash = hex::encode(Sha256::digest(&wheel));
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [[tool.uv.index]]
        name = "upstream"
        url = "{origin}/simple/"
        artifact-base-url = "{origin}/packages/"
        default = true
    "#, origin = origin.uri()})?;
    context.temp_dir.child("uv.lock").write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "basic-package"
        version = "0.1.0"
        source = {{ registry = "{origin}/simple/" }}
        wheels = [{{ url = "{origin}/packages/basic_package-0.1.0-py3-none-any.whl", hash = "sha256:{hash}" }}]

        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "basic-package" }}]

        [package.metadata]
        requires-dist = [{{ name = "basic-package", specifier = "==0.1.0" }}]
    "#, origin = origin.uri()})?;
    let lock_before = context.read_bytes("uv.lock");
    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"tampered"))
        .expect(1)
        .mount(&proxy)
        .await;
    let mut filters = vec![
        (escape(&proxy.uri()), "[PROXY]".to_owned()),
        (escape(&origin.uri()), "[ORIGIN]".to_owned()),
    ];
    filters.extend(
        context
            .filters()
            .into_iter()
            .map(|(pattern, replacement)| (pattern.to_owned(), replacement.to_owned())),
    );
    uv_snapshot!(filters, context.download()
        .arg("--frozen").arg("-o").arg("pkgs")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror={}/simple/", proxy.uri()))
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "upstream")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", proxy.uri())), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: hash mismatch for `[PROXY]/files/basic_package-0.1.0-py3-none-any.whl`:
             expected sha256: 7b6229db79b5800e4e98a351b5628c1c8a944533a2d428aeeaa7275a30d4ea82
             actual   sha256: d121be3103007b41edf96f8262925f8c7d61894afe9a041843b631f69445bc57
    ");
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert!(
        origin
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    assert_eq!(
        proxy
            .received_requests()
            .await
            .map(|requests| requests.len()),
        Some(1)
    );
    Ok(())
}

#[tokio::test]
async fn download_proxy_unmapped_artifact() -> Result<()> {
    let origin = MockServer::start().await;
    let proxy = MockServer::start().await;
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_HTTP_RETRIES, "0");
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0-py3-none-any.whl"),
    )?;
    let hash = hex::encode(Sha256::digest(&wheel));
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [[tool.uv.index]]
        name = "upstream"
        url = "{origin}/simple/"
        artifact-base-url = "{origin}/packages/"
        default = true
    "#, origin = origin.uri()})?;
    context.temp_dir.child("uv.lock").write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "basic-package"
        version = "0.1.0"
        source = {{ registry = "{origin}/simple/" }}
        wheels = [{{ url = "{origin}/other/basic_package-0.1.0-py3-none-any.whl", hash = "sha256:{hash}" }}]

        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "basic-package" }}]

        [package.metadata]
        requires-dist = [{{ name = "basic-package", specifier = "==0.1.0" }}]
    "#, origin = origin.uri()})?;
    let lock_before = context.read_bytes("uv.lock");
    let mut filters = vec![
        (escape(&proxy.uri()), "[PROXY]".to_owned()),
        (escape(&origin.uri()), "[ORIGIN]".to_owned()),
    ];
    filters.extend(
        context
            .filters()
            .into_iter()
            .map(|(pattern, replacement)| (pattern.to_owned(), replacement.to_owned())),
    );
    uv_snapshot!(filters, context.download()
        .arg("--frozen").arg("-o").arg("pkgs")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror={}/simple/", proxy.uri()))
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "upstream")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", proxy.uri())), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    error: Artifact URL `[ORIGIN]/other/basic_package-0.1.0-py3-none-any.whl` does not match the `artifact-base-url` prefix `[ORIGIN]/packages/`
    ");
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    let artifact = context
        .temp_dir
        .child("pkgs/basic_package-0.1.0-py3-none-any.whl");
    artifact.write_binary(&wheel)?;
    uv_snapshot!(filters, context.download()
        .arg("--frozen").arg("--offline").arg("-o").arg("pkgs")
        .env(EnvVars::UV_PROXY_INDEX, format!("mirror={}/simple/", proxy.uri()))
        .env(EnvVars::proxy_index_proxy_for("MIRROR"), "upstream")
        .env(EnvVars::proxy_index_artifact_base_url("MIRROR"), format!("{}/files/", proxy.uri())), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 0 artifacts (1 already existed) to pkgs
    ");
    assert_eq!(fs_err::read(artifact.path())?, wheel);
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert!(
        origin
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    assert!(
        proxy
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    Ok(())
}

/// A source-only lock downloads the original archive without preparing or building it.
#[tokio::test]
async fn download_proxy_source_from_toml() -> Result<()> {
    let origin = MockServer::start().await;
    let proxy = MockServer::start().await;
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_HTTP_RETRIES, "0");
    let source = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0.tar.gz"),
    )?;
    let hash = hex::encode(Sha256::digest(&source));
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [[tool.uv.index]]
        name = "upstream"
        url = "{origin}/simple/"
        artifact-base-url = "{origin}/packages/"
        default = true
        [[tool.uv.proxy-index]]
        name = "mirror"
        url = "{proxy}/simple/"
        proxy-for = "upstream"
        artifact-base-url = "{proxy}/files/"
    "#, origin = origin.uri(), proxy = proxy.uri()})?;
    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
        version = 1
        revision = 3
        requires-python = ">=3.12"

        [[package]]
        name = "basic-package"
        version = "0.1.0"
        source = {{ registry = "{origin}/simple/" }}
        sdist = {{ url = "{origin}/packages/basic_package-0.1.0.tar.gz", hash = "sha256:{hash}" }}

        [[package]]
        name = "project"
        version = "0.1.0"
        source = {{ virtual = "." }}
        dependencies = [{{ name = "basic-package" }}]

        [package.metadata]
        requires-dist = [{{ name = "basic-package", specifier = "==0.1.0" }}]
    "#, origin = origin.uri()})?;
    let lock_before = context.read_bytes("uv.lock");
    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0.tar.gz"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(source.clone()))
        .expect(1)
        .mount(&proxy)
        .await;
    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert_eq!(
        context.read_bytes("pkgs/basic_package-0.1.0.tar.gz"),
        source
    );
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert!(
        origin
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    assert_eq!(
        proxy
            .received_requests()
            .await
            .map(|requests| requests.len()),
        Some(1)
    );
    assert!(!context.temp_dir.child(".venv").exists());
    Ok(())
}

/// Default resolution and locked downloads use the same proxy while retaining canonical URLs.
#[tokio::test]
async fn download_proxy_resolve_and_locked() -> Result<()> {
    let origin = MockServer::start().await;
    let proxy = MockServer::start().await;
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_HTTP_RETRIES, "0");
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0-py3-none-any.whl"),
    )?;
    let hash = hex::encode(Sha256::digest(&wheel));
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [[tool.uv.index]]
        name = "upstream"
        url = "{origin}/simple/"
        artifact-base-url = "{origin}/packages/"
        default = true
    "#, origin = origin.uri()})?;

    let context = context
        .with_env(
            EnvVars::UV_PROXY_INDEX,
            format!("mirror={}/simple/", proxy.uri()),
        )
        .with_env(EnvVars::proxy_index_proxy_for("MIRROR"), "upstream")
        .with_env(
            EnvVars::proxy_index_artifact_base_url("MIRROR"),
            format!("{}/files/", proxy.uri()),
        );
    Mock::given(method("GET"))
        .and(path("/simple/basic-package/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(json!({
            "meta": { "api-version": "1.1" },
            "name": "basic-package",
            "files": [{
                "filename": "basic_package-0.1.0-py3-none-any.whl",
                "url": format!("{}/files/basic_package-0.1.0-py3-none-any.whl", proxy.uri()),
                "hashes": { "sha256": hash },
                "core-metadata": true,
                "upload-time": "2024-03-24T00:00:00Z"
            }]
        }).to_string(), "application/vnd.pypi.simple.v1+json"))
        .mount(&proxy)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl.metadata"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("Metadata-Version: 2.3\nName: basic-package\nVersion: 0.1.0\n"),
        )
        .mount(&proxy)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel.clone()))
        .expect(2)
        .mount(&proxy)
        .await;

    uv_snapshot!(context.filters(), context.download().arg("-o").arg("resolved"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to resolved
    ");
    let lock_before = context.read_bytes("uv.lock");
    assert_eq!(
        context.read_bytes("resolved/basic_package-0.1.0-py3-none-any.whl"),
        wheel
    );

    let context = context.with_cache_dir("locked-cache");
    uv_snapshot!(context.filters(), context.download().arg("--locked").arg("-o").arg("locked"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to locked
    ");
    assert_eq!(
        context.read_bytes("locked/basic_package-0.1.0-py3-none-any.whl"),
        wheel
    );
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert!(
        origin
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    assert!(!context.temp_dir.child(".venv").exists());
    Ok(())
}

/// Index spelling changes follow the upstream lock validation rules.
#[tokio::test]
async fn download_proxy_locked_rejects_index_changes() -> Result<()> {
    let origin = MockServer::start().await;
    let proxy = MockServer::start().await;
    let context = uv_test::test_context_with_versions!(&["3.12"])
        .with_env(EnvVars::UV_PREVIEW_FEATURES, "proxy-index")
        .with_env(EnvVars::UV_HTTP_RETRIES, "0");
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0-py3-none-any.whl"),
    )?;
    let hash = hex::encode(Sha256::digest(&wheel));
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["basic-package==0.1.0"]

        [[tool.uv.index]]
        name = "upstream"
        url = "{origin}/simple/"
        artifact-base-url = "{origin}/packages/"
        default = true
    "#, origin = origin.uri()})?;

    let context = context
        .with_env(
            EnvVars::UV_PROXY_INDEX,
            format!("mirror={}/simple/", proxy.uri()),
        )
        .with_env(EnvVars::proxy_index_proxy_for("MIRROR"), "upstream")
        .with_env(
            EnvVars::proxy_index_artifact_base_url("MIRROR"),
            format!("{}/files/", proxy.uri()),
        );
    Mock::given(method("GET"))
        .and(path("/simple/basic-package/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(json!({
            "meta": { "api-version": "1.1" },
            "name": "basic-package",
            "files": [{
                "filename": "basic_package-0.1.0-py3-none-any.whl",
                "url": format!("{}/files/basic_package-0.1.0-py3-none-any.whl", proxy.uri()),
                "hashes": { "sha256": hash },
                "core-metadata": true,
                "upload-time": "2024-03-24T00:00:00Z"
            }]
        }).to_string(), "application/vnd.pypi.simple.v1+json"))
        .mount(&proxy)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl.metadata"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("Metadata-Version: 2.3\nName: basic-package\nVersion: 0.1.0\n"),
        )
        .mount(&proxy)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel.clone()))
        .expect(1)
        .mount(&proxy)
        .await;

    uv_snapshot!(context.filters(), context.download().arg("-o").arg("resolved"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to resolved
    ");
    let lock_before = context.read_bytes("uv.lock");
    assert_eq!(
        context.read_bytes("resolved/basic_package-0.1.0-py3-none-any.whl"),
        wheel
    );

    uv_snapshot!(context.filters(), context.download()
        .arg("--locked")
        .arg("--default-index").arg(format!("{}/simple", origin.uri()))
        .arg("-o").arg("locked"), @r"
    exit_code: 1 (failure)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 2 packages in [TIME]
    error: The lockfile at `uv.lock` needs to be updated, but `--locked` was provided.
      cause: The index for locked package `basic-package==0.1.0` is no longer configured: <http://[LOCALHOST]/simple/>

    hint: To update the lockfile, run `uv lock`.
    ");
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert!(!context.temp_dir.child("locked").exists());
    assert!(
        origin
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );
    Ok(())
}

/// A convenience architecture flag uses the same marker environment as an upstream target.
#[test]
fn download_riscv64_markers() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig==2.0.0; platform_machine == 'riscv64'"]
    "#,
    )?;
    uv_snapshot!(context.filters(), context.download().arg("--platform").arg("linux")
        .arg("--machine").arg("riscv64").arg("-o").arg("riscv"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to riscv
    ");
    let lock_before = context.read_bytes("uv.lock");
    uv_snapshot!(context.filters(), context.download().arg("--frozen")
        .arg("--python-platform").arg("riscv64-unknown-linux").arg("-o").arg("explicit"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 1 artifact (0 already existed) to explicit
    ");
    assert_eq!(
        context.read_bytes("riscv/iniconfig-2.0.0-py3-none-any.whl"),
        context.read_bytes("explicit/iniconfig-2.0.0-py3-none-any.whl")
    );
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    Ok(())
}

#[test]
fn download_implementation_conflicts_with_python_request() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
    "#,
    )?;
    uv_snapshot!(context.filters(), context.download()
        .arg("--python").arg("pypy3.12")
        .arg("--implementation").arg("cpython")
        .arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Python request conflicts with --implementation cpython
    ");
    assert!(!context.temp_dir.child("pkgs").exists());
    Ok(())
}

/// Frozen member downloads retain member credentials while using native package selection.
#[tokio::test]
async fn download_workspace_selection_and_member_credentials() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.13"]);
    let server = MockServer::start().await;
    let wheel = fs_err::read(
        context
            .workspace_root
            .join("test/links/basic_package-0.1.0-py3-none-any.whl"),
    )?;
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "root"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = ["iniconfig==2.0.0"]

        [tool.uv.workspace]
        members = ["member"]
    "#,
    )?;
    let member = context.temp_dir.child("member/pyproject.toml");
    member.write_str(&formatdoc! {r#"
        [project]
        name = "child"
        version = "0.1.0"
        requires-python = ">=3.13"
        dependencies = ["basic-package @ {server}/files/basic_package-0.1.0-py3-none-any.whl"]

        [tool.uv]
        package = true
    "#, server = server.uri()})?;
    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel.clone()))
        .mount(&server)
        .await;
    context.lock().assert().success();
    let lock_before = context.read_bytes("uv.lock");
    member.write_str(&context.read("member/pyproject.toml").replace(
        &server.uri(),
        &format!("http://user:secret@{}", server.address()),
    ))?;
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/files/basic_package-0.1.0-py3-none-any.whl"))
        .and(basic_auth("user", "secret"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel.clone()))
        .expect(2)
        .mount(&server)
        .await;

    uv_snapshot!(context.filters(), context.download().arg("--frozen").arg("-o").arg("root"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Downloaded 1 artifact (0 already existed) to root
    ");
    assert!(
        context
            .temp_dir
            .child("root/iniconfig-2.0.0-py3-none-any.whl")
            .exists()
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("root").path())?.count(),
        1
    );
    assert!(
        server
            .received_requests()
            .await
            .is_some_and(|requests| requests.is_empty())
    );

    uv_snapshot!(context.filters(), context.download().arg("--frozen")
        .arg("--package").arg("child").arg("--implementation").arg("CPython")
        .arg("-o").arg("member-out"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    Downloaded 1 artifact (0 already existed) to member-out
    ");
    assert_eq!(
        context.read_bytes("member-out/basic_package-0.1.0-py3-none-any.whl"),
        wheel
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("member-out").path())?.count(),
        1
    );

    uv_snapshot!(context.filters(), context.download().arg("--frozen")
        .arg("--all-packages").arg("-o").arg("all"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.13.[X] interpreter at: [PYTHON-3.13]
    warning: Skipping local/editable source `child` (not materialized into --output-dir)
    Downloaded 2 artifacts (0 already existed) to all
    ");
    assert_eq!(
        context.read_bytes("all/basic_package-0.1.0-py3-none-any.whl"),
        wheel
    );
    assert!(
        context
            .temp_dir
            .child("all/iniconfig-2.0.0-py3-none-any.whl")
            .exists()
    );
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("all").path())?.count(),
        2
    );
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert!(!context.temp_dir.child(".venv").exists());
    Ok(())
}

#[test]
fn download_frozen_without_manifest() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["iniconfig==2.0.0"]
    "#,
    )?;
    context.lock().assert().success();
    let lock_before = context.read_bytes("uv.lock");
    fs_err::remove_file(context.temp_dir.child("pyproject.toml").path())?;
    uv_snapshot!(context.filters(), context.download().arg("--frozen")
        .arg("--preview-features").arg("frozen-lockfile")
        .arg("--group").arg("missing")
        .arg("--python").arg(context.temp_dir.child("missing-python").path())
        .arg("-o").arg("pkgs"), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: Group `missing` is not defined in the project's `dependency-groups` table
    ");
    assert!(!context.temp_dir.child("pkgs").exists());
    uv_snapshot!(context.filters(), context.download().arg("--frozen")
        .arg("--preview-features").arg("frozen-lockfile")
        .arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Downloaded 1 artifact (0 already existed) to pkgs
    ");
    assert!(
        context
            .temp_dir
            .child("pkgs/iniconfig-2.0.0-py3-none-any.whl")
            .exists()
    );
    assert_eq!(context.read_bytes("uv.lock"), lock_before);
    assert!(!context.temp_dir.child(".venv").exists());
    Ok(())
}

/// Upgrade refreshes a still-fresh index response before selecting a new version.
#[tokio::test]
async fn download_upgrade_refreshes_index() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    let server = MockServer::start().await;
    let first = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-1.0.0-py3-none-any.whl"),
    )?;
    let second = fs_err::read(
        context
            .workspace_root
            .join("test/links/ok-2.0.0-py3-none-any.whl"),
    )?;
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = ["ok"]

        [[tool.uv.index]]
        url = "{server}/simple/"
        default = true
    "#, server = server.uri()})?;
    Mock::given(method("GET"))
        .and(path("/simple/ok/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(
                    json!({
                        "meta": {"api-version": "1.1"}, "name": "ok",
                        "files": [{
                            "filename": "ok-1.0.0-py3-none-any.whl",
                            "url": format!("{}/files/ok-1.0.0-py3-none-any.whl", server.uri()),
                            "hashes": {"sha256": hex::encode(Sha256::digest(&first))},
                            "core-metadata": true, "upload-time": "2024-03-24T00:00:00Z"
                        }]
                    })
                    .to_string(),
                    "application/vnd.pypi.simple.v1+json",
                )
                .insert_header("cache-control", "public, max-age=3600"),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/ok-1.0.0-py3-none-any.whl.metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "Metadata-Version: 2.3
Name: ok
Version: 1.0.0
Requires-Python: >=3.8
",
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/ok-1.0.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(first.clone()))
        .mount(&server)
        .await;
    uv_snapshot!(context.filters(), context.download().arg("-o").arg("first"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to first
    ");
    assert_eq!(context.read_bytes("first/ok-1.0.0-py3-none-any.whl"), first);

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/simple/ok/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                json!({
                    "meta": {"api-version": "1.1"}, "name": "ok",
                    "files": [{
                        "filename": "ok-2.0.0-py3-none-any.whl",
                        "url": format!("{}/files/ok-2.0.0-py3-none-any.whl", server.uri()),
                        "hashes": {"sha256": hex::encode(Sha256::digest(&second))},
                        "core-metadata": true, "upload-time": "2024-03-24T00:00:00Z"
                    }]
                })
                .to_string(),
                "application/vnd.pypi.simple.v1+json",
            ),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/ok-2.0.0-py3-none-any.whl.metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "Metadata-Version: 2.3
Name: ok
Version: 2.0.0
Requires-Python: >=3.8
",
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/ok-2.0.0-py3-none-any.whl"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(second.clone()))
        .expect(1)
        .mount(&server)
        .await;
    uv_snapshot!(context.filters(), context.download().arg("--upgrade").arg("-o").arg("second"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 2 packages in [TIME]
    Downloaded 1 artifact (0 already existed) to second
    ");
    assert_eq!(
        context.read_bytes("second/ok-2.0.0-py3-none-any.whl"),
        second
    );
    assert!(
        !context
            .temp_dir
            .child("second/ok-1.0.0-py3-none-any.whl")
            .exists()
    );
    Ok(())
}

#[test]
fn download_implementation_preserves_pinned_version() -> Result<()> {
    let context = uv_test::test_context_with_versions!(&["3.12"]);
    context.temp_dir.child("pyproject.toml").write_str(
        r#"
        [project]
        name = "project"
        version = "0.1.0"
        requires-python = ">=3.12"
        dependencies = []
    "#,
    )?;
    context
        .temp_dir
        .child(".python-version")
        .write_str("pypy3.12")?;
    uv_snapshot!(context.filters(), context.download()
        .arg("--implementation").arg(" CP ").arg("-o").arg("pkgs"), @r"
    exit_code: 0 (success)
    ----- stderr -----
    Using CPython 3.12.[X] interpreter at: [PYTHON-3.12]
    Resolved 1 package in [TIME]
    Downloaded 0 artifacts (0 already existed) to pkgs
    ");
    assert!(!context.temp_dir.child(".venv").exists());
    assert_eq!(
        fs_err::read_dir(context.temp_dir.child("pkgs").path())?.count(),
        0
    );
    Ok(())
}
