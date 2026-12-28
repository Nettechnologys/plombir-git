#!/usr/bin/env bash
# Fills a local Maven repository with the plugins `mvn compile` and `mvn deploy`
# run, for the test that drives the stock client
# (crates/rg-http/tests/integration/package_live_client_tests.rs):
#
#   scripts/fetch-maven-plugins.sh <directory>
#   PLOMBIR_GIT_TEST_MAVEN_PLUGINS=<directory> cargo nextest run …
#
# Why this exists: the test starts from an empty local repository, so every run
# fetched all of the plugins from Maven Central again, and Central answers a
# runner that asks too often with 429 (card_a1ff95f14188). CI keeps the directory
# between its runs and comes here only without one. What an attempt has fetched
# stays for the next.
#
# The project below has to use the plugins the test's projects use. The test does
# not ask Central for one that is missing here; it fails.
set -euo pipefail

if [ $# -ne 1 ]; then
  echo "usage: $0 <directory>" >&2
  exit 2
fi
mkdir -p "$1"
repository="$(cd "$1" && pwd)"
project="$(mktemp -d)"
trap 'rm -rf "${project}"' EXIT

mkdir -p "${project}/src/main/java/plugins"
echo 'package plugins; public class Fetched {}' > "${project}/src/main/java/plugins/Fetched.java"
cat > "${project}/pom.xml" <<POM
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>plombir.plugins</groupId>
  <artifactId>fetched</artifactId>
  <version>1.0.0</version>
  <properties>
    <maven.compiler.release>17</maven.compiler.release>
    <project.build.sourceEncoding>UTF-8</project.build.sourceEncoding>
  </properties>
  <distributionManagement>
    <repository><id>nowhere</id><url>file://${project}/registry</url></repository>
  </distributionManagement>
</project>
POM
echo '<settings/>' > "${project}/settings.xml"

# `-U`: Maven remembers what it could not fetch and would not ask for it again.
fetch() {
  mvn -B -U -s "${project}/settings.xml" -f "${project}/pom.xml" \
    "-Dmaven.repo.local=${repository}" deploy
}

fetched=
for pause in 15 30 60 120 240 0; do
  if fetch; then
    fetched=yes
    break
  fi
  if [ "${pause}" -gt 0 ]; then
    echo "Maven Central did not give all of the plugins; the next attempt is in ${pause} s" >&2
    sleep "${pause}"
  fi
done
if [ -z "${fetched}" ]; then
  echo "Maven Central did not give all of the plugins" >&2
  exit 1
fi
# The project itself is no plugin, and what an attempt could not fetch is not worth keeping.
rm -rf "${repository}/plombir"
find "${repository}" -name '*.lastUpdated' -delete
