//! Maven, NuGet, RubyGems, npm, PyPI and Composer registries driven by the real
//! `mvn`, `gradle`, `dotnet`, `gem`, `npm`, `twine` with `pip`, and `composer`
//! (card_2465ef6e4954, card_01faee5afcc5).
//!
//! Which files a build uploads, where a client looks for the newest snapshot
//! and what it asks before a download is decided inside the client. Every one
//! runs with a home of its own, so neither the developer's configuration nor
//! their credentials take part.

use std::path::Path;
use std::process::Command;

use crate::common::{create_repo, register_full, spawn_test_app_with_db};

/// The address of one registry of a new repository, and a token for it.
async fn registry(owner: &str, format: &str) -> (String, String) {
    let (base, _db) = spawn_test_app_with_db().await;
    let (token, _) = register_full(&base, owner, &format!("{owner}@example.com")).await;
    create_repo(&base, &token, "registry").await;
    let base = base.trim_end_matches('/');
    (
        format!("{base}/api/v1/repos/{owner}/registry/packages/{format}"),
        token,
    )
}

fn run_ok(command: &mut Command) -> String {
    let output = command
        .output()
        .unwrap_or_else(|error| panic!("run {command:?}: {error}"));
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{command:?} failed:\n{said}");
    said
}

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn maven_project(artifact: &str, version: &str, registry: &str, dependency: &str) -> String {
    format!(
        "<project xmlns=\"http://maven.apache.org/POM/4.0.0\">\
         <modelVersion>4.0.0</modelVersion><groupId>com.example.live</groupId>\
         <artifactId>{artifact}</artifactId><version>{version}</version>\
         <properties><maven.compiler.release>17</maven.compiler.release>\
         <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding></properties>\
         <distributionManagement><repository><id>plombir</id><url>{registry}</url></repository>\
         </distributionManagement>\
         <repositories><repository><id>plombir</id><url>{registry}</url>\
         <snapshots><enabled>true</enabled><updatePolicy>always</updatePolicy></snapshots>\
         </repository></repositories><dependencies>{dependency}</dependencies></project>"
    )
}

/// A local repository with the plugins of Maven, which
/// `scripts/fetch-maven-plugins.sh` fills. Without one Maven fetches them from
/// Maven Central; with one it is not asked for anything.
const MAVEN_PLUGINS: &str = "PLOMBIR_GIT_TEST_MAVEN_PLUGINS";

// Multi-threaded because `Command::output()` blocks while the test server runs
// as another Tokio task in this process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "drives the stock mvn client and needs Maven Central or PLOMBIR_GIT_TEST_MAVEN_PLUGINS; run with --ignored"]
async fn mvn_deploys_a_release_and_a_snapshot_and_resolves_both() {
    let (registry, token) = registry("mvnliveowner", "maven").await;
    let sandbox = tempfile::tempdir().unwrap();
    let settings = sandbox.path().join("settings.xml");
    let plugins = std::env::var(MAVEN_PLUGINS)
        .ok()
        .filter(|directory| !directory.is_empty());
    // Nothing listens there, so a plugin that is missing fails at once.
    let central = plugins.as_ref().map_or("", |_| {
        "<mirrors><mirror><id>central</id><mirrorOf>central</mirrorOf>\
         <url>http://127.0.0.1:9/</url></mirror></mirrors>"
    });
    write(
        &settings,
        &format!(
            "<settings><servers><server><id>plombir</id><username>mvnliveowner</username>\
             <password>{token}</password></server></servers>{central}</settings>"
        ),
    );
    let mvn = |directory: &Path, repository: &str, goals: &[&str]| {
        run_ok(
            Command::new("mvn")
                .current_dir(directory)
                .args(["-B", "-s"])
                .arg(&settings)
                .arg(format!(
                    "-Dmaven.repo.local={}",
                    sandbox.path().join(repository).display()
                ))
                // Read after the one above, and never written to: what this
                // test publishes is in neither until a registry gives it.
                .args(
                    plugins
                        .iter()
                        .map(|plugins| format!("-Dmaven.repo.local.tail={plugins}")),
                )
                .args(goals),
        )
    };

    for (version, marker) in [
        ("1.0.0", "Release"),
        ("1.1.0-SNAPSHOT", "First"),
        ("1.1.0-SNAPSHOT", "Second"),
    ] {
        let library = sandbox.path().join(marker);
        write(
            &library.join("pom.xml"),
            &maven_project("live-lib", version, &registry, ""),
        );
        write(
            &library.join(format!("src/main/java/live/{marker}.java")),
            &format!("package live; public class {marker} {{}}"),
        );
        mvn(&library, "publisher", &["deploy"]);
    }
    // A resolver with nothing in its own cache compiles against each.
    for (version, class) in [("1.0.0", "Release"), ("1.1.0-SNAPSHOT", "Second")] {
        let consumer = sandbox.path().join(format!("uses-{class}"));
        write(
            &consumer.join("pom.xml"),
            &maven_project(
                "live-app",
                "1.0.0",
                &registry,
                &format!(
                    "<dependency><groupId>com.example.live</groupId>\
                     <artifactId>live-lib</artifactId><version>{version}</version></dependency>"
                ),
            ),
        );
        write(
            &consumer.join("src/main/java/app/App.java"),
            &format!("package app; class App {{ live.{class} library; }}"),
        );
        let said = mvn(&consumer, "consumer", &["compile"]);
        assert!(!said.contains("Checksum validation failed"), "{said}");
        let library = format!("Downloaded from plombir: {registry}/com/example/live/live-lib/");
        assert!(said.contains(&library), "{said}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "drives the stock gradle client; run with --ignored"]
async fn gradle_publishes_its_module_metadata_and_resolves_by_it() {
    let (registry, token) = registry("gradleliveowner", "maven").await;
    let sandbox = tempfile::tempdir().unwrap();
    let repository = format!(
        "maven {{ url = uri('{registry}'); allowInsecureProtocol = true; \
         credentials {{ username = 'gradleliveowner'; password = '{token}' }} }}"
    );
    let gradle = |directory: &Path, task: &str| {
        run_ok(
            Command::new("gradle")
                .current_dir(directory)
                .env("GRADLE_USER_HOME", sandbox.path().join("gradle-home"))
                .args(["--no-daemon", "--console=plain", task]),
        )
    };
    for version in ["1.0.0", "1.1.0-SNAPSHOT"] {
        let library = sandbox.path().join(version);
        write(
            &library.join("settings.gradle"),
            "rootProject.name = 'live-gradle-lib'\n",
        );
        write(
            &library.join("build.gradle"),
            &format!(
                "plugins {{ id 'java-library'; id 'maven-publish' }}\n\
                 group = 'com.example.live'\nversion = '{version}'\n\
                 publishing {{\n  publications {{ lib(MavenPublication) {{ from components.java }} }}\n  \
                 repositories {{ {repository} }}\n}}\n"
            ),
        );
        write(
            &library.join("src/main/java/live/Lib.java"),
            "package live; public class Lib {}",
        );
        let said = gradle(&library, "publish");
        assert!(!said.contains("Cannot upload checksum"), "{said}");

        let consumer = sandbox.path().join(format!("uses-{version}"));
        write(
            &consumer.join("settings.gradle"),
            "rootProject.name = 'live-gradle-app'\n",
        );
        write(
            &consumer.join("build.gradle"),
            &format!(
                "plugins {{ id 'java' }}\nrepositories {{ {repository} }}\n\
                 dependencies {{ implementation 'com.example.live:live-gradle-lib:{version}' }}\n"
            ),
        );
        write(
            &consumer.join("src/main/java/app/App.java"),
            "package app; class App { live.Lib library; }",
        );
        gradle(&consumer, "compileJava");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "drives the stock dotnet client; run with --ignored"]
async fn dotnet_pushes_with_a_key_and_restores() {
    let (registry, token) = registry("dotnetliveowner", "nuget").await;
    let sandbox = tempfile::tempdir().unwrap();
    let dotnet = |directory: &Path, args: &[&str]| {
        run_ok(
            Command::new("dotnet")
                .current_dir(directory)
                .env("HOME", sandbox.path())
                .env("DOTNET_CLI_HOME", sandbox.path())
                .env("NUGET_PACKAGES", sandbox.path().join("packages"))
                .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
                .env("DOTNET_NOLOGO", "1")
                .args(args),
        )
    };
    let framework = {
        let version = dotnet(sandbox.path(), &["--version"]);
        let major = version.trim().split('.').next().unwrap().to_owned();
        format!("net{major}.0")
    };
    // The only source: what is restored came from this registry.
    write(
        &sandbox.path().join("nuget.config"),
        &format!(
            "<configuration><packageSources><clear/><add key=\"plombir\" \
             value=\"{registry}/index.json\" allowInsecureConnections=\"true\"/>\
             </packageSources></configuration>"
        ),
    );
    let project = |package: &str| {
        format!(
            "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup>\
             <TargetFramework>{framework}</TargetFramework><PackageId>Live.Lib</PackageId>\
             <Version>1.0.0</Version></PropertyGroup><ItemGroup>{package}</ItemGroup></Project>"
        )
    };
    let library = sandbox.path().join("library");
    write(&library.join("library.csproj"), &project(""));
    write(
        &library.join("Lib.cs"),
        "namespace Live; public class Lib { }",
    );
    dotnet(&library, &["pack", "-o", "out"]);
    dotnet(
        &library,
        &[
            "nuget",
            "push",
            "out/Live.Lib.1.0.0.nupkg",
            "--source",
            "plombir",
            "--api-key",
            &token,
        ],
    );
    let consumer = sandbox.path().join("consumer");
    write(
        &consumer.join("consumer.csproj"),
        &project("<PackageReference Include=\"Live.Lib\" Version=\"1.0.0\"/>")
            .replace("<PackageId>Live.Lib", "<PackageId>Live.App"),
    );
    write(&consumer.join("App.cs"), "class App { Live.Lib library; }");
    dotnet(&consumer, &["build"]);
    dotnet(
        &library,
        &[
            "nuget",
            "delete",
            "Live.Lib",
            "1.0.0",
            "--source",
            "plombir",
            "--api-key",
            &token,
            "--non-interactive",
        ],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "drives the stock gem client; run with --ignored"]
async fn gem_pushes_installs_and_yanks() {
    let (registry, token) = registry("gemliveowner", "rubygems").await;
    let sandbox = tempfile::tempdir().unwrap();
    let gem = |args: &[&str]| {
        Command::new("gem")
            .current_dir(sandbox.path())
            .env("HOME", sandbox.path())
            .env("GEM_SPEC_CACHE", sandbox.path().join("specs"))
            .env("GEM_HOST_API_KEY", &token)
            .args(args)
            .output()
            .unwrap_or_else(|error| panic!("run gem {args:?}: {error}"))
    };
    let gem_ok = |args: &[&str]| {
        let output = gem(args);
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "gem {args:?} failed:\n{said}");
        said
    };
    write(&sandbox.path().join("lib/live.rb"), "LIVE = 1\n");
    for (name, dependency) in [
        ("plombir-live-dep", ""),
        (
            "plombir-live-gem",
            "s.add_runtime_dependency 'plombir-live-dep', '~> 1.0', '>= 1.0.0'",
        ),
    ] {
        write(
            &sandbox.path().join(format!("{name}.gemspec")),
            &format!(
                "Gem::Specification.new do |s|\n  s.name = '{name}'\n  s.version = '1.0.0'\n  \
                 s.summary = 'A test'\n  s.authors = ['Plombir']\n  s.files = ['lib/live.rb']\n  \
                 {dependency}\nend\n"
            ),
        );
        gem_ok(&["build", &format!("{name}.gemspec")]);
        let built = format!("{name}-1.0.0.gem");
        gem_ok(&["push", &built, "--host", &registry]);
        // `gem install` takes a gem lying in its directory before it asks any
        // registry, a yanked one as well.
        std::fs::remove_file(sandbox.path().join(built)).unwrap();
    }
    // `--source` is spelled the way the web interface shows it, without a slash
    // at the end; the public registry is left out.
    let install = |directory: &str| {
        [
            "install",
            "plombir-live-gem",
            "--version",
            "1.0.0",
            "--clear-sources",
            "--source",
            &registry,
            "--no-document",
            "--install-dir",
            directory,
        ]
        .map(str::to_owned)
    };
    let first = install("first");
    gem_ok(&first.each_ref().map(String::as_str));
    for name in ["plombir-live-gem", "plombir-live-dep"] {
        assert!(sandbox
            .path()
            .join(format!("first/gems/{name}-1.0.0/lib/live.rb"))
            .is_file());
    }
    let found = gem_ok(&[
        "search",
        "plombir-live",
        "--clear-sources",
        "--source",
        &registry,
    ]);
    assert!(found.contains("plombir-live-gem (1.0.0)"), "{found}");

    gem_ok(&[
        "yank",
        "plombir-live-gem",
        "-v",
        "1.0.0",
        "--host",
        &registry,
    ]);
    let second = install("second");
    let refused = gem(&second.each_ref().map(String::as_str));
    assert!(!refused.status.success(), "a yanked gem was installed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "drives the stock npm client; run with --ignored"]
async fn npm_publishes_installs_deprecates_and_unpublishes() {
    let (registry, token) = registry("npmcyclelive", "npm").await;
    let sandbox = tempfile::tempdir().unwrap();
    let npmrc = sandbox.path().join("npmrc");
    let address = registry.strip_prefix("http:").unwrap();
    write(
        &npmrc,
        &format!("registry={registry}/\n{address}/:_authToken={token}\n"),
    );
    // A cache for every call: what the registry says now, not what it said.
    let calls = std::cell::Cell::new(0);
    let npm = |directory: &str, args: &[&str]| {
        calls.set(calls.get() + 1);
        let output = Command::new("npm")
            .current_dir(sandbox.path().join(directory))
            .env("HOME", sandbox.path())
            .args(args)
            .arg("--userconfig")
            .arg(&npmrc)
            .arg("--cache")
            .arg(sandbox.path().join(format!("cache-{}", calls.get())))
            .output()
            .unwrap_or_else(|error| panic!("run npm {args:?}: {error}"));
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), said)
    };
    let npm_ok = |directory: &str, args: &[&str]| {
        let (success, said) = npm(directory, args);
        assert!(success, "npm {args:?} failed:\n{said}");
        said
    };
    let project = |directory: &str, version: &str, dependencies: &str| {
        write(
            &sandbox.path().join(directory).join("package.json"),
            &format!(
                r#"{{"name":"plombir-{directory}","version":"{version}","dependencies":{{{dependencies}}}}}"#
            ),
        );
        // npm packs the fixture too, and it is not the package's manifest.
        write(
            &sandbox.path().join(directory).join("fixtures/package.json"),
            r#"{"name":"foreign","version":"9.9.9","dependencies":{"nowhere":"*"}}"#,
        );
    };
    project("live-dep", "1.0.0", "");
    npm_ok("live-dep", &["publish"]);
    for version in ["1.0.0", "1.1.0"] {
        project("live-lib", version, r#""plombir-live-dep":"^1.0.0""#);
        npm_ok("live-lib", &["publish"]);
    }
    let (published_twice, said) = npm("live-lib", &["publish"]);
    assert!(!published_twice, "one version was published twice");
    assert!(!said.contains("[object Object]"), "{said}");

    npm_ok(
        "live-lib",
        &["deprecate", "plombir-live-lib@1.0.0", "use the newer one"],
    );
    write(&sandbox.path().join("consumer/package.json"), "{}");
    let said = npm_ok("consumer", &["install", "plombir-live-lib@1.0.0"]);
    assert!(said.contains("use the newer one"), "{said}");
    for name in ["plombir-live-lib", "plombir-live-dep"] {
        assert!(sandbox
            .path()
            .join(format!("consumer/node_modules/{name}/package.json"))
            .is_file());
    }

    npm_ok("consumer", &["unpublish", "plombir-live-lib@1.1.0"]);
    let latest = npm_ok("consumer", &["view", "plombir-live-lib", "version"]);
    assert!(latest.contains("1.0.0"), "{latest}");
    npm_ok("consumer", &["unpublish", "plombir-live-lib", "--force"]);
    let (installed, _) = npm("live-dep", &["install", "plombir-live-lib"]);
    assert!(!installed, "an unpublished package was installed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "drives the stock twine and pip clients; run with --ignored"]
async fn twine_uploads_and_pip_installs_a_project_with_an_underscore() {
    let (registry, token) = registry("twineliveowner", "pypi").await;
    let sandbox = tempfile::tempdir().unwrap();
    let wheel = sandbox
        .path()
        .join("plombir_live_wheel-1.0.0-py3-none-any.whl");
    std::fs::write(
        &wheel,
        crate::package_format_e2e_tests::zip_archive(&[
            ("plombir_live_wheel.py", b"LIVE = 1\n"),
            (
                "plombir_live_wheel-1.0.0.dist-info/METADATA",
                b"Metadata-Version: 2.1\nName: plombir_live_wheel\nVersion: 1.0.0\n",
            ),
            (
                "plombir_live_wheel-1.0.0.dist-info/WHEEL",
                b"Wheel-Version: 1.0\nGenerator: test\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
            ),
            (
                "plombir_live_wheel-1.0.0.dist-info/RECORD",
                b"plombir_live_wheel.py,,\nplombir_live_wheel-1.0.0.dist-info/METADATA,,\n\
                  plombir_live_wheel-1.0.0.dist-info/WHEEL,,\n\
                  plombir_live_wheel-1.0.0.dist-info/RECORD,,\n",
            ),
        ]),
    )
    .unwrap();
    run_ok(
        Command::new("twine")
            .env("HOME", sandbox.path())
            .args(["upload", "--non-interactive", "--username", "__token__"])
            .args(["--password", &token])
            .args(["--repository-url", &format!("{registry}/legacy/")])
            .arg(&wheel),
    );
    let site = sandbox.path().join("site");
    run_ok(
        Command::new("python3")
            .env("HOME", sandbox.path())
            .args(["-m", "pip", "install", "--no-cache-dir", "--target"])
            .arg(&site)
            .args(["--index-url", &format!("{registry}/simple/")])
            .arg("plombir_live_wheel"),
    );
    assert!(site.join("plombir_live_wheel.py").is_file());
}

/// Composer has no command that publishes: it packs the archive, and any HTTP
/// client sends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "drives the stock composer and curl clients; run with --ignored"]
async fn composer_installs_a_package_that_states_no_version() {
    let (registry, token) = registry("composerliveowner", "composer").await;
    let sandbox = tempfile::tempdir().unwrap();
    let composer = |directory: &Path, args: &[&str]| {
        run_ok(
            Command::new("composer")
                .current_dir(directory)
                .env("COMPOSER_HOME", sandbox.path().join("home"))
                .env("COMPOSER_CACHE_DIR", sandbox.path().join("cache"))
                .env("COMPOSER_ALLOW_SUPERUSER", "1")
                .arg("--no-interaction")
                .args(args),
        )
    };
    for (name, class, requires) in [
        ("base", "Base", ""),
        ("lib", "Lib", r#""plombir-live/base": "^1.0""#),
    ] {
        let project = sandbox.path().join(name);
        write(
            &project.join("composer.json"),
            &format!(
                r#"{{"name": "plombir-live/{name}", "description": "A test", "license": "MIT",
                    "require": {{{requires}}},
                    "autoload": {{"psr-4": {{"PlombirLive\\{class}\\": "src/"}}}}}}"#
            ),
        );
        write(
            &project.join("src/Live.php"),
            &format!("<?php namespace PlombirLive\\{class}; class Live {{}}\n"),
        );
        composer(&project, &["archive", "--format=zip", "--file=package"]);
        run_ok(
            Command::new("curl")
                .args(["--fail-with-body", "--silent", "--show-error"])
                .args(["--header", &format!("Authorization: Bearer {token}")])
                .args([
                    "--header",
                    &format!("Content-Disposition: attachment; filename=\"{name}-1.0.0.zip\""),
                    "--data-binary",
                ])
                .arg(format!("@{}", project.join("package.zip").display()))
                .arg(format!(
                    "{registry}/publish?name=plombir-live/{name}&version=1.0.0"
                )),
        );
    }
    let consumer = sandbox.path().join("consumer");
    write(
        &consumer.join("composer.json"),
        &format!(
            r#"{{"repositories": [{{"type": "composer", "url": "{registry}"}},
                {{"packagist.org": false}}],
                "require": {{"plombir-live/lib": "1.0.0"}}, "config": {{"secure-http": false}}}}"#
        ),
    );
    composer(&consumer, &["install"]);
    run_ok(Command::new("php").current_dir(&consumer).args([
        "-r",
        "require 'vendor/autoload.php'; new PlombirLive\\Lib\\Live; new PlombirLive\\Base\\Live;",
    ]));
}
