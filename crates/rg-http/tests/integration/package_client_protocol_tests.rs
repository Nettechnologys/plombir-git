//! What `mvn`, Gradle, `dotnet` and `gem` send, down to the slash and the
//! header, on the way from publishing a package to installing it
//! (card_2465ef6e4954). The clients themselves run in
//! `package_live_client_tests`.

use std::io::Read as _;

use reqwest::{Client, Method, StatusCode};
use sha2::Digest as _;

use crate::common::{create_repo, register_full, spawn_test_app_with_db};
use crate::package_format_e2e_tests::{bare_gem, zip_archive};

pub(crate) async fn registry() -> (String, String) {
    let (base, _db) = spawn_test_app_with_db().await;
    let (session, _) = register_full(&base, "client-owner", "client-owner@example.com").await;
    create_repo(&base, &session, "registry").await;
    let token = access_token(&base, &session).await;
    (base, token)
}

pub(crate) async fn access_token(base: &str, session: &str) -> String {
    let response = Client::new()
        .post(format!("{base}/api/v1/users/tokens"))
        .bearer_auth(session)
        .json(&serde_json::json!({"name": "packages", "scopes": "repo"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    response.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn maven_url(base: &str, path: &str) -> String {
    format!("{base}/api/v1/repos/client-owner/registry/packages/maven/{path}")
}

async fn put(
    base: &str,
    token: &str,
    path: &str,
    body: impl Into<Vec<u8>>,
) -> (StatusCode, String) {
    let response = Client::new()
        .put(maven_url(base, path))
        .basic_auth("client-owner", Some(token))
        .body(body.into())
        .send()
        .await
        .unwrap();
    (response.status(), response.text().await.unwrap())
}

async fn get(base: &str, path: &str) -> (StatusCode, Vec<u8>) {
    let response = Client::new()
        .get(maven_url(base, path))
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.bytes().await.unwrap().to_vec())
}

fn pom(group: &str, artifact: &str, version: &str) -> String {
    format!(
        "<?xml version=\"1.0\"?>\n<project><modelVersion>4.0.0</modelVersion>\
         <groupId>{group}</groupId><artifactId>{artifact}</artifactId>\
         <version>{version}</version></project>"
    )
}

fn jar(marker: &str) -> Vec<u8> {
    zip_archive(&[("marker.txt", marker.as_bytes())])
}

/// Gradle publishes a `.module` beside every POM, the signing plugins an
/// `.asc` for every file, the SBOM plugins a JSON and an XML document. Each
/// comes with checksums, of which Gradle sends four. A group of one word puts
/// the checksums of the version list one directory higher than the others.
#[tokio::test]
async fn maven_stores_every_file_a_build_publishes() {
    let (base, token) = registry().await;
    for (group, directory) in [("com.example", "com/example"), ("example", "example")] {
        let version = format!("{directory}/lib/1.0.0");
        let files: Vec<(&str, Vec<u8>)> = vec![
            ("lib-1.0.0.jar", jar("lib")),
            ("lib-1.0.0.pom", pom(group, "lib", "1.0.0").into()),
            ("lib-1.0.0.module", br#"{"formatVersion":"1.1"}"#.to_vec()),
            (
                "lib-1.0.0.jar.asc",
                b"-----BEGIN PGP SIGNATURE-----".to_vec(),
            ),
            (
                "lib-1.0.0-cyclonedx.json",
                br#"{"bomFormat":"CycloneDX"}"#.to_vec(),
            ),
            (
                "lib-1.0.0-cyclonedx.xml",
                b"<?xml version=\"1.0\"?><bom/>".to_vec(),
            ),
            ("lib-1.0.0-dist.tar.bz2", b"BZh91AY&SY".to_vec()),
        ];
        for (name, body) in &files {
            let path = format!("{version}/{name}");
            let (status, answer) = put(&base, &token, &path, body.clone()).await;
            assert!(status.is_success(), "PUT {path}: {status} {answer}");
            for (suffix, digest) in [
                ("sha1", hex::encode(sha1::Sha1::digest(body))),
                ("sha256", hex::encode(sha2::Sha256::digest(body))),
                ("sha512", hex::encode(sha2::Sha512::digest(body))),
            ] {
                let path = format!("{path}.{suffix}");
                let (status, answer) = put(&base, &token, &path, digest.clone()).await;
                assert!(status.is_success(), "PUT {path}: {status} {answer}");
                assert_eq!(
                    get(&base, &path).await,
                    (StatusCode::OK, digest.into()),
                    "{path}"
                );
                let (status, _) = put(&base, &token, &path, "00").await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "wrong {path}");
            }
            assert_eq!(
                get(&base, &path).await,
                (StatusCode::OK, body.clone()),
                "{path}"
            );
        }

        let list = format!("{directory}/lib/maven-metadata.xml");
        let (status, xml) = get(&base, &list).await;
        assert_eq!(status, StatusCode::OK);
        for (suffix, digest) in [
            ("sha1", hex::encode(sha1::Sha1::digest(&xml))),
            ("sha256", hex::encode(sha2::Sha256::digest(&xml))),
            ("sha512", hex::encode(sha2::Sha512::digest(&xml))),
        ] {
            let path = format!("{list}.{suffix}");
            let (status, answer) = put(&base, &token, &path, "00").await;
            assert!(status.is_success(), "PUT {path}: {status} {answer}");
            assert_eq!(
                get(&base, &path).await,
                (StatusCode::OK, digest.into()),
                "{path}"
            );
        }
    }
}

/// Taking files the registry cannot read does not mean taking anything: the
/// name has to be one of this version, and a POM or an archive is still
/// checked for being one.
#[tokio::test]
async fn maven_refuses_a_file_that_is_not_of_the_version() {
    let (base, token) = registry().await;
    for (name, body) in [
        ("other-1.0.0.module", b"{}".to_vec()),
        ("lib-2.0.0.module", b"{}".to_vec()),
        ("lib-1.0.01.module", b"{}".to_vec()),
        ("lib-1.0.0", b"{}".to_vec()),
        ("lib-1.0.0.module", Vec::new()),
        ("lib-1.0.0.pom", b"not a POM".to_vec()),
        ("lib-1.0.0.pom", pom("com.example", "other", "1.0.0").into()),
        ("lib-1.0.0.jar", b"not an archive".to_vec()),
    ] {
        let path = format!("com/example/lib/1.0.0/{name}");
        let (status, answer) = put(&base, &token, &path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "PUT {path}: {answer}");
    }
    let (_, list) = get(&base, "com/example/lib/maven-metadata.xml").await;
    let list = String::from_utf8(list).unwrap();
    assert!(
        !list.contains("1.0.0"),
        "a refused file left a version: {list}"
    );
}

/// A snapshot is stored under the time of its build, and a resolver learns
/// which build is the newest from the metadata of the version. `<snapshot>` is
/// all Gradle reads, `<snapshotVersions>` is what Maven reads.
#[tokio::test]
async fn maven_metadata_of_a_snapshot_names_its_newest_build() {
    let (base, token) = registry().await;
    let directory = "com/example/lib/1.1.0-SNAPSHOT";
    let metadata = format!("{directory}/maven-metadata.xml");
    assert_eq!(get(&base, &metadata).await.0, StatusCode::NOT_FOUND);

    let old = "lib-1.1.0-20261226.101010-1";
    let new = "lib-1.1.0-20261226.111111-2";
    // Built once: an archive says when it was made.
    let newest = jar("new");
    for (name, body) in [
        (
            format!("{old}.pom"),
            pom("com.example", "lib", "1.1.0-SNAPSHOT").into(),
        ),
        (format!("{old}.jar"), jar("old")),
        (format!("{old}-sources.jar"), jar("old sources")),
        (format!("{new}.jar"), newest.clone()),
        (format!("{new}.jar.asc"), b"signature".to_vec()),
        (
            format!("{new}.pom"),
            pom("com.example", "lib", "1.1.0-SNAPSHOT").into(),
        ),
    ] {
        let (status, answer) = put(&base, &token, &format!("{directory}/{name}"), body).await;
        assert!(status.is_success(), "PUT {name}: {status} {answer}");
    }
    // The client's own copy is accepted and does not become the answer.
    let (status, _) = put(&base, &token, &metadata, "<metadata/>").await;
    assert!(status.is_success());

    let (status, xml) = get(&base, &metadata).await;
    assert_eq!(status, StatusCode::OK);
    let sha1 = hex::encode(sha1::Sha1::digest(&xml));
    assert_eq!(
        get(&base, &format!("{metadata}.sha1")).await.1,
        sha1.into_bytes()
    );
    let xml: String = String::from_utf8(xml).unwrap().split_whitespace().collect();
    for part in [
        "<groupId>com.example</groupId><artifactId>lib</artifactId>\
         <version>1.1.0-SNAPSHOT</version>",
        "<snapshot><timestamp>20261226.111111</timestamp><buildNumber>2</buildNumber></snapshot>",
        "<lastUpdated>20261226111111</lastUpdated>",
        "<snapshotVersion><extension>jar</extension>\
         <value>1.1.0-20261226.111111-2</value><updated>20261226111111</updated>",
        "<snapshotVersion><extension>jar.asc</extension><value>1.1.0-20261226.111111-2</value>",
        "<snapshotVersion><classifier>sources</classifier><extension>jar</extension>\
         <value>1.1.0-20261226.101010-1</value>",
    ] {
        let part: String = part.split_whitespace().collect();
        assert!(xml.contains(&part), "{part} is missing from {xml}");
    }
    assert_eq!(
        get(&base, &format!("{directory}/{new}.jar")).await,
        (StatusCode::OK, newest)
    );
    let (_, list) = get(&base, "com/example/lib/maven-metadata.xml").await;
    let list = String::from_utf8(list).unwrap();
    assert!(list.contains("<version>1.1.0-SNAPSHOT</version>"), "{list}");
}

fn nupkg(version: &str) -> Vec<u8> {
    let nuspec = format!(
        "<package><metadata><id>Client.Lib</id><version>{version}</version></metadata></package>"
    );
    zip_archive(&[("Client.Lib.nuspec", nuspec.as_bytes())])
}

/// `dotnet nuget push` ends the publish address with a slash and sends the key
/// in a header of its own, `dotnet nuget delete` puts the version below it.
#[tokio::test]
async fn nuget_push_and_delete_as_dotnet_sends_them() {
    let (base, token) = registry().await;
    let (stranger, _) = register_full(&base, "client-other", "client-other@example.com").await;
    let stranger = access_token(&base, &stranger).await;
    let client = Client::new();
    let push = |key: Option<&str>, version: &str| {
        let part = reqwest::multipart::Part::bytes(nupkg(version)).file_name("package.nupkg");
        let request = client
            .put(format!(
                "{base}/api/v1/repos/client-owner/registry/packages/nuget/publish/"
            ))
            .multipart(reqwest::multipart::Form::new().part("package", part));
        match key {
            Some(key) => request.header("X-NuGet-ApiKey", key),
            None => request,
        }
    };

    for key in [None, Some("AZ"), Some("ifp_revoked")] {
        let refused = push(key, "1.0.0").send().await.unwrap();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{key:?}");
        assert!(
            refused.headers().contains_key("www-authenticate"),
            "{key:?}"
        );
    }
    let refused = push(Some(&stranger), "1.0.0").send().await.unwrap();
    assert!(refused.status().is_client_error(), "{}", refused.status());
    // Some servers want a key and look at the password only, so a key that is
    // none does not spoil the credentials beside it.
    let pushed = push(Some("AZ"), "1.0.0")
        .basic_auth("client-owner", Some(&token))
        .send()
        .await
        .unwrap();
    assert_eq!(pushed.status(), StatusCode::CREATED);
    let pushed = push(Some(&token), "1.1.0").send().await.unwrap();
    assert_eq!(pushed.status(), StatusCode::CREATED);
    let again = push(Some(&token), "1.1.0").send().await.unwrap();
    assert_eq!(again.status(), StatusCode::CONFLICT, "--skip-duplicate");

    let listed = || async {
        let index: serde_json::Value = Client::new()
            .get(format!(
                "{base}/api/v1/repos/client-owner/registry/packages/nuget/query?q=client.lib"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        index["data"][0]["version"].as_str().map(str::to_owned)
    };
    assert_eq!(listed().await.as_deref(), Some("1.1.0"));
    let delete = |key: &str| {
        client
            .delete(format!(
                "{base}/api/v1/repos/client-owner/registry/packages/nuget/publish/client.lib/1.1.0"
            ))
            .header("X-NuGet-ApiKey", key)
    };
    let refused = delete(&stranger).send().await.unwrap();
    assert!(refused.status().is_client_error(), "{}", refused.status());
    assert_eq!(listed().await.as_deref(), Some("1.1.0"));
    let deleted = delete(&token).send().await.unwrap();
    assert!(deleted.status().is_success(), "{}", deleted.status());
    assert_eq!(listed().await.as_deref(), Some("1.0.0"), "unlisted");
}

/// The key header is the credential of a push and of nothing else.
#[tokio::test]
async fn the_nuget_key_signs_in_nowhere_else() {
    let (base, token) = registry().await;
    let answer = Client::new()
        .get(format!("{base}/api/v1/users/tokens"))
        .header("X-NuGet-ApiKey", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::UNAUTHORIZED);
}

fn gem(name: &str, version: &str, platform: &str) -> Vec<u8> {
    bare_gem(&format!(
        "name: {name}\nversion: {version}\nplatform: {platform}\nsummary: A gem\n\
         dependencies:\n- !ruby/object:Gem::Dependency\n  name: rack\n  type: :runtime\n  \
         requirement: !ruby/object:Gem::Requirement\n    requirements:\n    - - \">=\"\n      \
         - !ruby/object:Gem::Version\n        version: '2.0'\n"
    ))
}

fn holds(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|window| window == text.as_bytes())
}

/// `gem install` asks the root of the source whether it has a compact index,
/// then `info/{gem}`, and for the specification of the gem it chose it goes to
/// `quick/`. The lists are for `gem search`, `gem outdated` and `gem fetch`.
#[tokio::test]
async fn gem_finds_everything_it_asks_for_before_the_download() {
    let (base, token) = registry().await;
    let client = Client::new();
    for (version, platform) in [
        ("1.0.0", "ruby"),
        ("1.0.0", "x86_64-linux"),
        ("1.10.0", "ruby"),
        ("1.9.0", "ruby"),
        ("2.0.0.rc1", "ruby"),
    ] {
        let pushed = client
            .post(format!(
                "{base}/api/v1/repos/client-owner/registry/packages/rubygems/api/v1/gems"
            ))
            .header("Authorization", &token)
            .body(gem("client-gem", version, platform))
            .send()
            .await
            .unwrap();
        assert_eq!(pushed.status(), StatusCode::CREATED, "{version} {platform}");
    }

    let root = client
        .head(format!(
            "{base}/api/v1/repos/client-owner/registry/packages/rubygems/"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(root.status(), StatusCode::OK);

    let quick = |file: &'static str| {
        client
            .get(format!(
                "{base}/api/v1/repos/client-owner/registry/packages/rubygems/quick/Marshal.4.8/{file}"
            ))
            .send()
    };
    for (file, platform) in [
        ("client-gem-1.0.0.gemspec.rz", "ruby"),
        ("client-gem-1.0.0-x86_64-linux.gemspec.rz", "x86_64-linux"),
    ] {
        let answer = quick(file).await.unwrap();
        assert_eq!(answer.status(), StatusCode::OK, "{file}");
        let packed = answer.bytes().await.unwrap();
        let mut spec = Vec::new();
        flate2::read::ZlibDecoder::new(packed.as_ref())
            .read_to_end(&mut spec)
            .unwrap();
        assert!(
            spec.starts_with(b"\x04\x08u:\x17Gem::Specification"),
            "{file}"
        );
        for text in ["client-gem", "1.0.0", "A gem", "rack", "2.0", platform] {
            assert!(holds(&spec, text), "{file} says nothing of {text}");
        }
    }
    for file in ["client-gem-3.0.0.gemspec.rz", "client-gem-1.0.0.gem"] {
        assert_eq!(
            quick(file).await.unwrap().status(),
            StatusCode::NOT_FOUND,
            "{file}"
        );
    }

    let list = |answer: reqwest::Response| async move {
        assert_eq!(answer.status(), StatusCode::OK);
        let packed = answer.bytes().await.unwrap();
        let mut rows = Vec::new();
        flate2::read::GzDecoder::new(packed.as_ref())
            .read_to_end(&mut rows)
            .unwrap();
        ["1.0.0", "1.9.0", "1.10.0", "2.0.0.rc1", "x86_64-linux"].map(|text| holds(&rows, text))
    };
    let all = client.get(format!(
        "{base}/api/v1/repos/client-owner/registry/packages/rubygems/specs.4.8.gz"
    ));
    assert_eq!(
        list(all.send().await.unwrap()).await,
        [true, true, true, false, true]
    );
    let latest = client.get(format!(
        "{base}/api/v1/repos/client-owner/registry/packages/rubygems/latest_specs.4.8.gz"
    ));
    assert_eq!(
        list(latest.send().await.unwrap()).await,
        [true, false, true, false, true],
        "the newest of each platform"
    );
    let prerelease = client.get(format!(
        "{base}/api/v1/repos/client-owner/registry/packages/rubygems/prerelease_specs.4.8.gz"
    ));
    assert_eq!(
        list(prerelease.send().await.unwrap()).await,
        [false, false, false, true, false]
    );
}

/// `gem yank` sends a form in a `DELETE`, and the platform only when it was
/// given one.
#[tokio::test]
async fn gem_yank_takes_the_build_it_names_off_the_index() {
    let (base, token) = registry().await;
    let (stranger, _) = register_full(&base, "client-other", "client-other@example.com").await;
    let stranger = access_token(&base, &stranger).await;
    let client = Client::new();
    for platform in ["ruby", "x86_64-linux"] {
        let pushed = client
            .post(format!(
                "{base}/api/v1/repos/client-owner/registry/packages/rubygems/api/v1/gems"
            ))
            .header("Authorization", &token)
            .body(gem("client-gem", "1.0.0", platform))
            .send()
            .await
            .unwrap();
        assert_eq!(pushed.status(), StatusCode::CREATED);
    }
    let yank = |key: Option<&str>, form: &[(&str, &str)]| {
        let request = client
            .request(
                Method::DELETE,
                format!(
                    "{base}/api/v1/repos/client-owner/registry/packages/rubygems/api/v1/gems/yank"
                ),
            )
            .form(form);
        match key {
            Some(key) => request.header("Authorization", key),
            None => request,
        }
    };
    let info = || async {
        let answer = client
            .get(format!(
                "{base}/api/v1/repos/client-owner/registry/packages/rubygems/info/client-gem"
            ))
            .send()
            .await
            .unwrap();
        let body = answer.text().await.unwrap();
        (
            body.contains("1.0.0 "),
            body.contains("1.0.0-x86_64-linux "),
        )
    };
    let ruby = [("gem_name", "client-gem"), ("version", "1.0.0")];
    let native = [ruby[0], ruby[1], ("platform", "x86_64-linux")];

    let refused = yank(None, &ruby).send().await.unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let refused = yank(Some(&stranger), &ruby).send().await.unwrap();
    assert!(refused.status().is_client_error(), "{}", refused.status());
    let absent = [ruby[0], ("version", "9.9.9")];
    let absent = yank(Some(&token), &absent).send().await.unwrap();
    assert_eq!(absent.status(), StatusCode::NOT_FOUND);
    assert_eq!(info().await, (true, true));

    let yanked = yank(Some(&token), &native).send().await.unwrap();
    assert_eq!(yanked.status(), StatusCode::OK);
    let said = yanked.text().await.unwrap();
    assert!(said.contains("client-gem") && !said.contains('{'), "{said}");
    assert_eq!(info().await, (true, false));
    let yanked = yank(Some(&token), &ruby).send().await.unwrap();
    assert_eq!(yanked.status(), StatusCode::OK);
    assert_eq!(info().await, (false, false));
}
