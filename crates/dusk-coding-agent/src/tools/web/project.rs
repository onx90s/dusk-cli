//! Resolve version hints from bounded, local dependency metadata.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncReadExt;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

const MAX_MANIFEST_BYTES: u64 = 2 * 1024 * 1024;
static VERSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^v?[0-9]+(?:\.[0-9]+){0,3}(?:[-+.][0-9A-Za-z][0-9A-Za-z.+-]*)?$").expect("valid version pattern")
});

pub(super) fn valid_package(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.starts_with('/')
        && !value.contains("..")
        && !value.contains('\\')
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"@/._-".contains(&byte))
}

pub(super) fn valid_version(value: &str) -> bool {
    value.len() <= 64 && VERSION.is_match(value)
}

pub(super) fn fold_text(text: &str) -> String {
    text.nfd().filter(|ch| !is_combining_mark(*ch)).flat_map(char::to_lowercase).collect()
}

pub(super) fn has_term(text: &str, term: &str) -> bool {
    let folded = fold_text(text);
    let term = fold_text(term);
    if term.is_empty() {
        return false;
    }
    folded.match_indices(&term).any(|(start, matched)| {
        let word = |ch: char| ch.is_alphanumeric() || ch == '_';
        !folded[..start].ends_with(word) && !folded[start + matched.len()..].starts_with(word)
    })
}

pub(super) async fn version(cwd: &Path, package: &str) -> Option<String> {
    for root in cwd.ancestors().take(8).filter(|path| path.parent().is_some()) {
        let member = cwd.strip_prefix(root).unwrap_or(Path::new(""));
        if let Some(version) = version_at(root, member, package).await {
            return Some(version);
        }
        if tokio::fs::try_exists(root.join(".git")).await.unwrap_or(false) {
            break;
        }
    }
    None
}

async fn version_at(cwd: &Path, member: &Path, package: &str) -> Option<String> {
    if let Some(lock) = read(cwd, "package-lock.json").await
        && let Ok(lock) = serde_json::from_str::<Value>(&lock)
        && let Some(version) = lock["packages"][format!("node_modules/{package}")]["version"]
            .as_str()
            .or_else(|| lock["dependencies"][package]["version"].as_str())
            .filter(|version| valid_version(version))
    {
        return Some(version.into());
    }
    if let Some(lock) = read(cwd, "pnpm-lock.yaml").await
        && let Some(version) = pnpm_version(&lock, member, package)
    {
        return Some(version);
    }
    if let Some(lock) = read(cwd, "Cargo.lock").await
        && let Some(version) = package_version(&lock, package, str::to_owned)
    {
        return Some(version.into());
    }
    if let Some(lock) = read(cwd, "uv.lock").await
        && let Some(version) = package_version(&lock, package, python_name)
    {
        return Some(version.into());
    }
    if let Some(manifest) = read(cwd, "package.json").await
        && let Ok(manifest) = serde_json::from_str::<Value>(&manifest)
        && let Some(version) = ["dependencies", "devDependencies", "optionalDependencies"]
            .iter()
            .find_map(|kind| manifest[*kind][package].as_str().filter(|version| valid_version(version)))
    {
        return Some(version.into());
    }
    let requirements = read(cwd, "requirements.txt").await?;
    requirements.lines().find_map(|line| {
        let (name, version) = line.split('#').next()?.trim().split_once("==")?;
        (python_name(name.trim()) == python_name(package) && valid_version(version.trim()))
            .then(|| version.trim().into())
    })
}

async fn read(cwd: &Path, file: &str) -> Option<String> {
    let file = tokio::fs::File::open(cwd.join(file)).await.ok()?;
    let mut text = String::new();
    let len = file.take(MAX_MANIFEST_BYTES + 1).read_to_string(&mut text).await.ok()?;
    (len as u64 <= MAX_MANIFEST_BYTES).then_some(text)
}

fn pnpm_version(lock: &str, member: &Path, package: &str) -> Option<String> {
    let document = serde_yaml_ng::Deserializer::from_str(lock).last()?;
    let lock = serde_yaml_ng::Value::deserialize(document).ok()?;
    for path in member.ancestors() {
        let relative = path.to_str()?.replace('\\', "/");
        let importer = if relative.is_empty() { "." } else { &relative };
        for group in ["dependencies", "devDependencies", "optionalDependencies"] {
            let entry = &lock["importers"][importer][group][package];
            if let Some(version) = entry["version"].as_str().or_else(|| entry.as_str())
                && let Some(pin) = version.split('(').next().filter(|pin| valid_version(pin))
            {
                return Some(pin.to_owned());
            }
        }
    }
    None
}

fn python_name(name: &str) -> String {
    name.split(['-', '_', '.']).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("-").to_ascii_lowercase()
}

fn package_version<'a>(lock: &'a str, package: &str, normalize: impl Fn(&str) -> String) -> Option<&'a str> {
    let package = normalize(package);
    let mut versions = lock.split("[[package]]").skip(1).filter_map(|block| {
        let mut lines = block.lines();
        let name = lines.by_ref().find_map(|line| line.trim().strip_prefix("name = \""))?.strip_suffix('"')?;
        if normalize(name) != package {
            return None;
        }
        let version = lines.find_map(|line| line.trim().strip_prefix("version = \""))?.strip_suffix('"')?;
        valid_version(version).then_some(version)
    });
    let version = versions.next()?;
    versions.all(|other| other == version).then_some(version)
}

pub(super) fn docs_domains(package: &str) -> &'static [&'static str] {
    match package {
        "next" => &["nextjs.org"],
        "react" | "react-dom" => &["react.dev"],
        "typescript" => &["typescriptlang.org"],
        "vue" => &["vuejs.org"],
        "vite" => &["vite.dev"],
        "tokio" => &["docs.rs", "tokio.rs"],
        "axum" | "serde" | "reqwest" | "sqlx" | "clap" => &["docs.rs"],
        "django" => &["docs.djangoproject.com"],
        "fastapi" => &["fastapi.tiangolo.com"],
        "pydantic" => &["docs.pydantic.dev"],
        "numpy" => &["numpy.org"],
        "pandas" => &["pandas.pydata.org"],
        _ => &[],
    }
}

/// Discover documentation hosts for `package` from static mappings plus local workspace manifests
/// (`node_modules/<package>/package.json`, `Cargo.toml`, `package.json`, `pyproject.toml`).
pub(super) async fn package_docs_domains(cwd: &Path, package: &str) -> Vec<String> {
    let mut domains: Vec<String> = docs_domains(package).iter().map(|domain| (*domain).to_owned()).collect();
    let mut push_url = |raw: &str| {
        let Some(url) = Url::parse(raw.trim()).ok().filter(|url| matches!(url.scheme(), "http" | "https")) else {
            return;
        };
        let Some(host) = url.host_str().map(|host| host.trim_start_matches("www.").to_ascii_lowercase()) else {
            return;
        };
        if host.contains('.') && !domains.iter().any(|existing| existing == &host) {
            domains.push(host);
        }
    };
    for root in cwd.ancestors().take(8).filter(|path| path.parent().is_some()) {
        // 1. Installed Node package metadata (most accurate for JS/TS deps)
        if let Some(pkg_json) = read(root, &format!("node_modules/{package}/package.json")).await
            && let Ok(manifest) = serde_json::from_str::<Value>(&pkg_json)
        {
            if let Some(homepage) = manifest["homepage"].as_str() {
                push_url(homepage);
            }
            if let Some(repo) = manifest["repository"].as_str().or_else(|| manifest["repository"]["url"].as_str()) {
                push_url(repo.strip_prefix("git+").unwrap_or(repo));
            }
        }
        // 2. Cargo.toml (if workspace crate or explicit Cargo.lock entry implies docs.rs)
        if let Some(cargo_toml) = read(root, "Cargo.toml").await {
            if let Some(urls) = toml_package_urls(&cargo_toml, package) {
                for url in urls {
                    push_url(&url);
                }
            } else if cargo_toml_mentions_dep(&cargo_toml, package) {
                push_url("https://docs.rs");
            }
        }
        // 3. pyproject.toml project URLs
        if let Some(pyproject) = read(root, "pyproject.toml").await
            && let Some(urls) = toml_package_urls(&pyproject, package)
        {
            for url in urls {
                push_url(&url);
            }
        }
        if tokio::fs::try_exists(root.join(".git")).await.unwrap_or(false) {
            break;
        }
    }
    domains.truncate(6);
    domains
}

fn toml_package_urls(toml: &str, package: &str) -> Option<Vec<String>> {
    let target = python_name(package);
    let mut in_package = false;
    let mut in_urls = false;
    let mut matches_name = false;
    let mut urls = Vec::new();
    for raw in toml.lines() {
        let line = raw.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_package = matches!(line, "[package]" | "[project]" | "[workspace.package]");
            in_urls = line.eq_ignore_ascii_case("[project.urls]");
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = key.trim().trim_matches('"').to_ascii_lowercase();
        let value = value.trim().trim_matches('"');
        if in_package && key == "name" {
            matches_name = python_name(value) == target;
        }
        if (in_package && matches!(key.as_str(), "documentation" | "homepage" | "repository"))
            || (in_urls && matches!(key.as_str(), "documentation" | "docs" | "homepage" | "repository" | "source"))
        {
            urls.push(value.to_owned());
        }
    }
    (matches_name && !urls.is_empty()).then_some(urls)
}

fn cargo_toml_mentions_dep(toml: &str, package: &str) -> bool {
    let mut in_deps = false;
    for raw in toml.lines() {
        let line = raw.split('#').next().unwrap_or_default().trim();
        if line.starts_with('[') {
            in_deps = line.contains("dependencies");
            continue;
        }
        if in_deps
            && let Some((key, _)) = line.split_once('=')
            && key.trim().trim_matches('"').eq_ignore_ascii_case(package)
        {
            return true;
        }
    }
    false
}

pub(super) fn url_mentions_version(url: &Url, version: &str) -> bool {
    let matches = |value: &str| value.trim_start_matches('v').eq_ignore_ascii_case(version.trim_start_matches('v'));
    url.path_segments().is_some_and(|mut segments| segments.any(matches))
        || url
            .query_pairs()
            .any(|(key, value)| matches!(key.as_ref(), "v" | "version" | "tag" | "ref") && matches(&value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_pinned_versions_without_guessing_a_range_or_conflicting_crates() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package-lock.json"),
            r#"{"packages":{"node_modules/@sample/client":{"version":"18.3.1"}}}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("package.json"), r#"{"dependencies":{"another":"^2.1.0"}}"#).unwrap();
        std::fs::write(
            dir.path().join("Cargo.lock"),
            "[[package]]\nname = \"dusk-one\"\nversion = \"2.0.0\"\n[[package]]\nname = \"dusk-many\"\nversion = \"1.0.0\"\n[[package]]\nname = \"dusk-many\"\nversion = \"2.0.0\"",
        )
        .unwrap();
        std::fs::write(dir.path().join("requirements.txt"), "sample-py==1.8.0 # pin").unwrap();
        assert_eq!(version(dir.path(), "@sample/client").await.as_deref(), Some("18.3.1"));
        assert_eq!(version(dir.path(), "dusk-one").await.as_deref(), Some("2.0.0"));
        assert_eq!(version(dir.path(), "sample-py").await.as_deref(), Some("1.8.0"));
        assert_eq!(version(dir.path(), "dusk-many").await, None);
        assert_eq!(version(dir.path(), "another").await, None);
    }

    #[tokio::test]
    async fn resolves_pnpm_workspace_importers_and_uv_normalized_package_names() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("apps/web/src");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            dir.path().join("pnpm-lock.yaml"),
            "lockfileVersion: '9.0'\n---\nlockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n      next:\n        version: 16.0.0\n  apps/web:\n    dependencies:\n      next:\n        version: 15.4.3(react@19.0.0)\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("uv.lock"), "[[package]]\nname = \"sample-py\"\nversion = \"1.8.0\"\n").unwrap();
        assert_eq!(version(&app, "next").await.as_deref(), Some("15.4.3"));
        assert_eq!(version(&app, "Sample_Py").await.as_deref(), Some("1.8.0"));
    }

    #[test]
    fn has_term_handles_unicode_and_accent_folding() {
        assert!(has_term("Configuração de memória nativa", "configuracao"));
        assert!(has_term("Configuracao de memoria nativa", "memória"));
        assert!(!has_term("memorial", "memória"));
        assert!(!has_term("desconfiguração", "configuração"));
        assert!(has_term("preço do café hoje", "cafe"));
    }

    #[tokio::test]
    async fn discovers_docs_domains_from_local_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let pkg_dir = dir.path().join("node_modules/custom-lib");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(
            pkg_dir.join("package.json"),
            r#"{"name":"custom-lib","homepage":"https://docs.customlib.dev/guide","repository":{"url":"git+https://github.com/org/custom-lib.git"}}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"my-app\"\nversion = \"0.1.0\"\n[dependencies]\nspecial-crate = \"1.0\"\n",
        )
        .unwrap();
        let node_domains = package_docs_domains(dir.path(), "custom-lib").await;
        assert_eq!(node_domains, vec!["docs.customlib.dev", "github.com"]);
        let rust_domains = package_docs_domains(dir.path(), "special-crate").await;
        assert_eq!(rust_domains, vec!["docs.rs"]);
    }

    #[test]
    fn exact_version_uses_url_segments_or_version_parameters() {
        for (url, expected) in [
            ("https://docs.example.org/ref/v1.2.3", true),
            ("https://docs.example.org/ref/v1.2.3-rc.1", false),
            ("https://docs.example.org/ref/v1.2.30", false),
            ("https://docs.example.org/reference?version=v1.2.3", true),
            ("https://docs.example.org/reference?search=1.2.3", false),
        ] {
            assert_eq!(url_mentions_version(&Url::parse(url).unwrap(), "1.2.3"), expected, "{url}");
        }
    }
}
