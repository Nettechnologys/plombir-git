use std::collections::BTreeSet;
use std::path::Path;

use crate::common::{
    create_repo, register_full, spawn_test_app_with_db, spawn_test_app_with_db_and_repo_root,
};
use crate::package_format_e2e_tests::{package_cases, protocol_index_cases};

async fn create_private_repo(base: &str, token: &str, name: &str) -> i64 {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/api/v1/repos", base))
        .bearer_auth(token)
        .json(&serde_json::json!({
            "name": name,
            "is_private": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "create private repo failed");
    resp.json::<serde_json::Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap()
}

async fn publish_generic_package(base: &str, token: &str, owner: &str, repo: &str) {
    publish_generic_version(base, token, owner, repo, "1.0.0").await;
}

async fn publish_generic_version(base: &str, token: &str, owner: &str, repo: &str, version: &str) {
    let client = reqwest::Client::new();
    let resp = client
        .post(format!(
            "{}/api/v1/repos/{}/{}/packages/generic/publish?name=sample&version={}",
            base, owner, repo, version
        ))
        .bearer_auth(token)
        .header(
            reqwest::header::CONTENT_DISPOSITION,
            "attachment; filename=\"sample.bin\"",
        )
        .body("package-bytes")
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.text().await.unwrap();
    assert_eq!(status, 201, "publish package failed: {body}");
}

#[tokio::test]
async fn private_package_list_requires_read_access() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (owner_token, _owner_id) = register_full(&base, "pkg_owner", "pkg_owner@example.com").await;
    let (other_token, _other_id) = register_full(&base, "pkg_other", "pkg_other@example.com").await;
    create_private_repo(&base, &owner_token, "private-packages").await;
    publish_generic_package(&base, &owner_token, "pkg_owner", "private-packages").await;

    let anon_resp = client
        .get(format!(
            "{}/api/v1/repos/pkg_owner/private-packages/packages/generic/list",
            base
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(anon_resp.status(), 404);

    let other_resp = client
        .get(format!(
            "{}/api/v1/repos/pkg_owner/private-packages/packages/generic/list",
            base
        ))
        .bearer_auth(&other_token)
        .send()
        .await
        .unwrap();
    assert_eq!(other_resp.status(), 404);

    let owner_resp = client
        .get(format!(
            "{}/api/v1/repos/pkg_owner/private-packages/packages/generic/list",
            base
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(owner_resp.status(), 200);
    let body: serde_json::Value = owner_resp.json().await.unwrap();
    assert_eq!(body["packages"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn private_package_publish_requires_write_access() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (owner_token, _owner_id) =
        register_full(&base, "pkg_write_owner", "pkg_write_owner@example.com").await;
    let (other_token, _other_id) =
        register_full(&base, "pkg_write_other", "pkg_write_other@example.com").await;
    create_private_repo(&base, &owner_token, "private-write").await;

    let other_resp = client
        .post(format!(
            "{}/api/v1/repos/pkg_write_owner/private-write/packages/generic/publish?name=sample&version=1.0.0",
            base
        ))
        .bearer_auth(&other_token)
        .header(
            reqwest::header::CONTENT_DISPOSITION,
            "attachment; filename=\"sample.bin\"",
        )
        .body("package-bytes")
        .send()
        .await
        .unwrap();
    assert_eq!(other_resp.status(), 404);

    let owner_resp = client
        .post(format!(
            "{}/api/v1/repos/pkg_write_owner/private-write/packages/generic/publish?name=sample&version=1.0.0",
            base
        ))
        .bearer_auth(&owner_token)
        .header(
            reqwest::header::CONTENT_DISPOSITION,
            "attachment; filename=\"sample.bin\"",
        )
        .body("package-bytes")
        .send()
        .await
        .unwrap();
    let status = owner_resp.status();
    let body = owner_resp.text().await.unwrap();
    assert_eq!(status, 201, "owner publish failed: {body}");
}

/// The version list behind a package's page — the control that answers "which
/// releases of this exist, and may I see them".
///
/// It is a separate route from the package list next to it and carries the
/// releases themselves, so a repository turned private with the list still
/// readable would keep publishing its release history to anybody who kept the
/// URL. Nothing named this route until now.
#[tokio::test]
async fn private_package_versions_require_read_access() {
    let (base, _db) = spawn_test_app_with_db().await;
    let client = reqwest::Client::new();
    let (owner_token, _owner_id) =
        register_full(&base, "pkg_ver_owner", "pkg_ver_owner@example.com").await;
    let (other_token, _other_id) =
        register_full(&base, "pkg_ver_other", "pkg_ver_other@example.com").await;
    create_private_repo(&base, &owner_token, "private-versions").await;
    publish_generic_version(
        &base,
        &owner_token,
        "pkg_ver_owner",
        "private-versions",
        "1.0.0",
    )
    .await;
    publish_generic_version(
        &base,
        &owner_token,
        "pkg_ver_owner",
        "private-versions",
        "2.0.0",
    )
    .await;

    let anon_resp = client
        .get(format!(
            "{}/api/v1/repos/pkg_ver_owner/private-versions/packages/generic/sample/versions",
            base
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(anon_resp.status(), 404);

    let other_resp = client
        .get(format!(
            "{}/api/v1/repos/pkg_ver_owner/private-versions/packages/generic/sample/versions",
            base
        ))
        .bearer_auth(&other_token)
        .send()
        .await
        .unwrap();
    assert_eq!(other_resp.status(), 404);

    let owner_resp = client
        .get(format!(
            "{}/api/v1/repos/pkg_ver_owner/private-versions/packages/generic/sample/versions",
            base
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(owner_resp.status(), 200);
    let body: serde_json::Value = owner_resp.json().await.unwrap();
    let mut versions: Vec<&str> = body["versions"]
        .as_array()
        .expect("the response carries a version array")
        .iter()
        .map(|v| v["version"].as_str().expect("each entry names its version"))
        .collect();
    versions.sort_unstable();
    assert_eq!(
        versions,
        ["1.0.0", "2.0.0"],
        "both published releases are listed"
    );

    // A package nobody published is the caller asking for something that does
    // not exist, not an empty release history.
    let unknown = client
        .get(format!(
            "{}/api/v1/repos/pkg_ver_owner/private-versions/packages/generic/absent/versions",
            base
        ))
        .bearer_auth(&owner_token)
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
}

/// What a registry client signs in with.
async fn access_token(base: &str, session: &str) -> String {
    let answer = reqwest::Client::new()
        .post(format!("{base}/api/v1/users/tokens"))
        .bearer_auth(session)
        .json(&serde_json::json!({ "name": "registry", "scopes": "repo" }))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 201);
    answer.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

/// A repository with a package of every format and an image.
struct Shelf {
    base: String,
    http: reqwest::Client,
    /// Addresses below `/packages/`, one segment each.
    addresses: Vec<Vec<String>>,
    /// Those of them that hand out a published file.
    files: Vec<Vec<String>>,
    image: Vec<String>,
}

impl Shelf {
    async fn stock(base: &str, session: &str) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let mut shelf = Self {
            base: base.to_string(),
            http,
            addresses: Vec::new(),
            files: Vec::new(),
            image: Vec::new(),
        };
        let row = |segments: &[&str]| segments.iter().map(ToString::to_string).collect();
        for case in package_cases() {
            let published = shelf
                .http
                .post(format!(
                    "{base}/api/v1/repos/matrix-owner/matrix-repo/packages/{}/publish?name={}&version={}",
                    case.package_type, case.name, case.version
                ))
                .bearer_auth(session)
                .header(
                    reqwest::header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{}\"", case.filename),
                )
                .body(case.body)
                .send()
                .await
                .unwrap();
            assert_eq!(published.status(), 201, "{}", case.package_type);
            let (kind, name, version) = (case.package_type, case.name, case.version);
            shelf.addresses.extend([
                row(&[kind, "list"]),
                row(&[kind, name, "versions"]),
                row(&[kind, name, version]),
            ]);
            shelf.files.push(row(&[kind, name, version, case.filename]));
        }
        shelf
            .addresses
            .extend(protocol_index_cases().iter().map(|case| row(case.segments)));
        shelf.files.extend([
            row(&["rubygems", "gems", "matrix-gem-1.0.0.gem"]),
            row(&[
                "maven",
                "com",
                "example",
                "matrix-maven",
                "1.0.0",
                "matrix-maven-1.0.0.pom",
            ]),
            row(&[
                "nuget",
                "package",
                "matrix.nuget",
                "1.0.0",
                "matrix.nuget.1.0.0.nupkg",
            ]),
        ]);
        shelf.addresses.extend(shelf.files.clone());
        shelf.push_an_image(session).await;
        shelf
    }

    async fn push_an_image(&mut self, session: &str) {
        let base = self.base.clone();
        let image = format!("{base}/v2/matrix-owner/matrix-repo");
        let token = self
            .registry_token(Some(("matrix-owner", session)), "pull,push")
            .await;
        let config = "{}";
        let digest = format!(
            "sha256:{}",
            hex::encode(<sha2::Sha256 as sha2::Digest>::digest(config))
        );
        let started = self
            .http
            .post(format!("{image}/blobs/uploads/"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(started.status(), 202);
        let at = reqwest::Url::parse(&base)
            .unwrap()
            .join(started.headers()["location"].to_str().unwrap())
            .unwrap();
        let finished = self
            .http
            .put(at)
            .query(&[("digest", &digest)])
            .bearer_auth(&token)
            .body(config)
            .send()
            .await
            .unwrap();
        assert_eq!(finished.status(), 201);
        let media_type = "application/vnd.oci.image.manifest.v1+json";
        let manifest = serde_json::json!({
            "schemaVersion": 2, "mediaType": media_type, "layers": [],
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "size": config.len(), "digest": digest,
            },
        });
        let tagged = self
            .http
            .put(format!("{image}/manifests/v1"))
            .bearer_auth(&token)
            .header("content-type", media_type)
            .body(manifest.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(tagged.status(), 201);
        self.image = vec![
            "tags/list".to_string(),
            "manifests/v1".to_string(),
            format!("blobs/{digest}"),
        ];
    }

    async fn registry_token(&self, account: Option<(&str, &str)>, actions: &str) -> String {
        let mut request = self
            .http
            .get(format!("{}/v2/auth/token", self.base))
            .query(&[(
                "scope",
                format!("repository:matrix-owner/matrix-repo:{actions}"),
            )]);
        if let Some((name, session)) = account {
            let password = access_token(&self.base, session).await;
            request = request.basic_auth(name, Some(password));
        }
        let answer = request.send().await.unwrap();
        assert_eq!(answer.status(), 200);
        answer.json::<serde_json::Value>().await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// What `credential` is answered at `addresses` of `repo`.
    async fn answers(
        &self,
        repo: &str,
        addresses: &[Vec<String>],
        credential: Option<&str>,
    ) -> BTreeSet<u16> {
        let mut answers = BTreeSet::new();
        for segments in addresses {
            let mut url = reqwest::Url::parse(&format!("{}/api/v1/repos/{repo}", self.base))
                .expect("an address");
            url.path_segments_mut()
                .unwrap()
                .push("packages")
                .extend(segments);
            let mut request = self.http.get(url);
            if let Some(credential) = credential {
                request = request.bearer_auth(credential);
            }
            answers.insert(request.send().await.unwrap().status().as_u16());
        }
        answers
    }

    async fn image_answers(&self, repo: &str, token: &str) -> BTreeSet<u16> {
        let mut answers = BTreeSet::new();
        for address in &self.image {
            let answer = self
                .http
                .get(format!("{}/v2/{repo}/{address}", self.base))
                .bearer_auth(token)
                .send()
                .await
                .unwrap();
            answers.insert(answer.status().as_u16());
        }
        answers
    }

    async fn change(
        &self,
        method: reqwest::Method,
        path: &str,
        session: &str,
        body: serde_json::Value,
    ) {
        let answer = self
            .http
            .request(method.clone(), format!("{}/api/v1{path}", self.base))
            .bearer_auth(session)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = answer.status();
        let text = answer.text().await.unwrap();
        assert!(status.is_success(), "{method} {path}: {status} {text}");
    }
}

/// Whoever read a registry while it was public stops at the change, on every
/// address a client of any format uses, and so does what they were issued.
#[tokio::test]
async fn a_registry_closes_moves_and_goes_with_its_repository() {
    use reqwest::Method;
    use serde_json::json;

    const OLD: &str = "matrix-owner/matrix-repo";
    const NEW: &str = "matrix-org/matrix-repo";
    let set = |statuses: &[u16]| statuses.iter().copied().collect::<BTreeSet<u16>>();

    let (base, _db) = spawn_test_app_with_db().await;
    let (owner, _) = register_full(&base, "matrix-owner", "matrix-owner@example.com").await;
    let (reader, _) = register_full(&base, "matrix-reader", "matrix-reader@example.com").await;
    create_repo(&base, &owner, "matrix-repo").await;
    let shelf = Shelf::stock(&base, &owner).await;
    let all = &shelf.addresses;

    let mut pulls = Vec::new();
    for (who, account) in [
        ("nobody", None),
        ("a reader", Some(("matrix-reader", reader.as_str()))),
        ("the owner", Some(("matrix-owner", owner.as_str()))),
    ] {
        let token = shelf.registry_token(account, "pull").await;
        pulls.push((who, token));
    }
    for credential in [None, Some(reader.as_str())] {
        assert_eq!(shelf.answers(OLD, all, credential).await, set(&[200]));
    }
    for (who, token) in &pulls {
        assert_eq!(shelf.image_answers(OLD, token).await, set(&[200]), "{who}");
    }

    // Closed.
    let private = json!({ "is_private": true });
    shelf
        .change(Method::PATCH, &format!("/repos/{OLD}"), &owner, private)
        .await;
    assert_eq!(shelf.answers(OLD, all, None).await, set(&[401, 404]));
    assert_eq!(shelf.answers(OLD, all, Some(&reader)).await, set(&[404]));
    assert_eq!(shelf.answers(OLD, all, Some(&owner)).await, set(&[200]));
    for (who, token) in &pulls[..2] {
        let answers = shelf.image_answers(OLD, token).await;
        assert!(
            answers.is_subset(&set(&[401, 403, 404])),
            "{who} still pulls the image: {answers:?}"
        );
    }
    assert_eq!(shelf.image_answers(OLD, &pulls[2].1).await, set(&[200]));

    // Moved, still private; then the old name goes to a public repository.
    shelf
        .change(
            Method::POST,
            "/orgs",
            &owner,
            json!({ "name": "matrix-org" }),
        )
        .await;
    shelf
        .change(
            Method::POST,
            &format!("/repos/{OLD}/transfer"),
            &owner,
            json!({ "new_owner": "matrix-org" }),
        )
        .await;
    for repo in [OLD, NEW] {
        assert_eq!(shelf.answers(repo, all, None).await, set(&[401, 404]));
        assert_eq!(shelf.answers(repo, all, Some(&reader)).await, set(&[404]));
        for (who, token) in &pulls[..2] {
            let answers = shelf.image_answers(repo, token).await;
            assert!(
                answers.is_subset(&set(&[401, 403, 404])),
                "{who} still pulls the image of {repo}: {answers:?}"
            );
        }
    }
    assert_eq!(shelf.answers(NEW, all, Some(&owner)).await, set(&[200]));
    create_repo(&base, &owner, "matrix-repo").await;
    assert_eq!(
        shelf.answers(OLD, &shelf.files, Some(&owner)).await,
        set(&[404]),
        "the name brought the files of the repository that had it"
    );

    // Deleted, by its owner too; and the name again brings nothing back.
    shelf
        .change(Method::DELETE, &format!("/repos/{NEW}"), &owner, json!({}))
        .await;
    assert_eq!(shelf.answers(NEW, all, None).await, set(&[401, 404]));
    assert_eq!(shelf.answers(NEW, all, Some(&owner)).await, set(&[404]));
    shelf
        .change(
            Method::POST,
            "/repos",
            &owner,
            json!({ "name": "matrix-repo", "org": "matrix-org" }),
        )
        .await;
    assert_eq!(
        shelf.answers(NEW, &shelf.files, Some(&owner)).await,
        set(&[404])
    );
}

/// A request whose path is sent exactly as written: a client library would
/// resolve the dots first.
async fn send_as_written(
    base: &str,
    request: &str,
    credential: Option<&str>,
    body: &[u8],
) -> (u16, Vec<u8>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let host = base.strip_prefix("http://").unwrap();
    let mut stream = tokio::net::TcpStream::connect(host).await.unwrap();
    let authorization = credential.map_or(String::new(), |credential| {
        format!("Authorization: Bearer {credential}\r\n")
    });
    let head = format!(
        "{request} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{authorization}Content-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).await.unwrap();
    let split = answer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a whole head");
    let status = std::str::from_utf8(&answer[9..12])
        .unwrap()
        .parse()
        .unwrap();
    (status, answer[split + 4..].to_vec())
}

fn percent(text: &str) -> String {
    text.bytes().map(|byte| format!("%{byte:02X}")).collect()
}

/// Every file below `root` with `needle` in it, relative to `root`.
fn files_holding(root: &Path, needle: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                directories.push(path);
            } else if std::fs::read(&path)
                .unwrap()
                .windows(needle.len())
                .any(|window| window == needle)
            {
                found.push(path.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    found.sort();
    found
}

/// A name, a version and a file name are the publisher's to choose, and never
/// say where on the disk the file goes.
#[tokio::test]
async fn a_package_cannot_name_its_way_out_of_its_repository() {
    const OUT: &[&str] = &[
        "..",
        ".",
        "../../../../outside",
        "..\\..\\outside",
        "%2e%2e%2f%2e%2e%2foutside",
        "/tmp/outside",
        "in/../../../outside",
        "in\0side",
    ];
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (owner, _) = register_full(&base, "pkg-path", "pkg-path@example.com").await;
    create_repo(&base, &owner, "open").await;
    let packages = "/api/v1/repos/pkg-path/open/packages";

    let mut stored = Vec::new();
    for hostile in OUT {
        for place in ["name", "version", "filename"] {
            let pick =
                |this: &str, plain: &str| percent(if this == place { hostile } else { plain });
            let (name, version, file) = (
                pick("name", "sample"),
                pick("version", "1.0.0"),
                pick("filename", "sample.bin"),
            );
            let body = format!("escaping {place} {hostile:?}");
            let answer = reqwest::Client::new()
                .post(format!(
                    "{base}{packages}/generic/publish?name={name}&version={version}"
                ))
                .bearer_auth(&owner)
                .header(
                    reqwest::header::CONTENT_DISPOSITION,
                    format!("attachment; filename*=UTF-8''{file}"),
                )
                .body(body.clone())
                .send()
                .await
                .unwrap();
            let status = answer.status().as_u16();
            assert!(
                matches!(status, 200 | 201 | 400),
                "generic {place} {hostile:?}: {status}"
            );
            if status != 400 {
                stored.push((format!("generic/{name}/{version}/{file}"), body));
            }
        }
        // Maven's address is its own layout; the file belongs to the version.
        for place in ["artifact", "version"] {
            let pick =
                |this: &str, plain: &str| percent(if this == place { hostile } else { plain });
            let (artifact, version) = (pick("artifact", "lib"), pick("version", "1.0"));
            let address = format!("maven/com/{artifact}/{version}/{artifact}%2D{version}%2Emodule");
            let body = format!("escaping maven {place} {hostile:?}");
            let (status, answer) = send_as_written(
                &base,
                &format!("PUT {packages}/{address}"),
                Some(&owner),
                body.as_bytes(),
            )
            .await;
            assert!(
                matches!(status, 200 | 201 | 400 | 404),
                "maven {place} {hostile:?}: {status} {}",
                String::from_utf8_lossy(&answer)
            );
            if matches!(status, 200 | 201) {
                stored.push((address, body));
            }
        }
    }
    for protocol in ["generic/", "maven/"] {
        assert!(
            stored
                .iter()
                .any(|(address, _)| address.starts_with(protocol)),
            "every {protocol} name was refused, so nothing below is proven"
        );
    }
    let on_disk = files_holding(repo_root.parent().unwrap(), b"escaping ");
    assert_eq!(on_disk.len(), stored.len(), "{on_disk:#?}");
    for path in &on_disk {
        assert!(path.starts_with("repos/packages/pkg-path/open/"), "{path}");
    }
    // Kept under the name it was given, and under no other.
    for (address, body) in &stored {
        let (status, answer) =
            send_as_written(&base, &format!("GET {packages}/{address}"), None, b"").await;
        assert_eq!(
            (status, String::from_utf8_lossy(&answer).as_ref()),
            (200, body.as_str()),
            "{address}"
        );
    }
}

/// The address of a public registry does not lead into a private one beside it.
#[tokio::test]
async fn a_download_address_does_not_climb_into_another_repository() {
    let (base, _db, repo_root) = spawn_test_app_with_db_and_repo_root().await;
    let (owner, _) = register_full(&base, "pkg-climb", "pkg-climb@example.com").await;
    create_repo(&base, &owner, "open").await;
    create_private_repo(&base, &owner, "hidden").await;
    for repo in ["open", "hidden"] {
        publish_generic_package(&base, &owner, "pkg-climb", repo).await;
    }
    let files = files_holding(&repo_root, b"package-bytes");
    let hidden = files
        .iter()
        .find(|path| path.contains("/hidden/"))
        .unwrap_or_else(|| panic!("the private package is on the disk: {files:?}"));
    let packages = "/api/v1/repos/pkg-climb/open/packages";
    let (status, _) = send_as_written(
        &base,
        &format!("GET {packages}/generic/sample/1.0.0/sample.bin"),
        None,
        b"",
    )
    .await;
    assert_eq!(status, 200, "baseline: the public file is served");

    for below in [
        "generic/sample/1.0.0/",
        "generic/sample/",
        "generic/",
        "maven/com/example/lib/1.0/",
        "maven/com/example/",
        "rubygems/gems/",
    ] {
        for up in ["..", "%2e%2e", ".%2E"] {
            for slash in ["/", "%2f", "%5C", "\\"] {
                for depth in 1..=8 {
                    let climb = format!("{up}{slash}").repeat(depth);
                    // From the account's directory, the packages' and the root.
                    for tail in hidden
                        .match_indices('/')
                        .map(|(at, _)| &hidden[at + 1..])
                        .chain([hidden.as_str()])
                        .filter(|tail| tail.contains("hidden/"))
                    {
                        let address = format!("{below}{climb}{}", tail.replace('/', slash));
                        let (status, answer) =
                            send_as_written(&base, &format!("GET {packages}/{address}"), None, b"")
                                .await;
                        assert!(
                            matches!(status, 400 | 401 | 404),
                            "{address}: {status} {}",
                            String::from_utf8_lossy(&answer)
                        );
                    }
                }
            }
        }
    }
}
