//! Reads the `golem-py-sdk` wheel without running Python.
//!
//! The wheel contains the `golem` package and the prepared runtime and
//! bindings in `golem/_prepared`. Reading the wheel checks every file against
//! the wheel's `RECORD` and the wheel's version against this assembler's
//! version, then verifies the prepared assets with `Prepared::read`, which
//! checks their format, their initialization WIT and the digest of every
//! blob. Nothing is regenerated or compiled when a check fails.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use async_zip::tokio::read::fs::ZipFileReader;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use componentize_py::prepared::Prepared;
use regex::Regex;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// The distribution name of the SDK.
pub const DISTRIBUTION: &str = "golem-py-sdk";

/// The version of the SDK that this assembler builds with: the version of
/// this crate in the normalized PEP 440 form that the wheel's file name and
/// requirements use. `cargo make set-version` sets both versions. hatchling
/// writes the metadata version as `pyproject.toml` states it, so the wheel
/// reader compares its normalized form.
pub fn sdk_version() -> &'static str {
    static VERSION: LazyLock<String> = LazyLock::new(|| python_version(env!("CARGO_PKG_VERSION")));
    &VERSION
}

/// Converts a Golem version, such as `1.6.4-rc.2`, to the normalized PEP 440
/// form that wheel file names use, such as `1.6.4rc2`. It follows the version
/// grammar and normalization of the `packaging` library, which hatchling
/// uses. A version that PEP 440 cannot express, such as `1.6.0-rc2.2`, is
/// returned unchanged; building the wheel fails on it.
fn python_version(version: &str) -> String {
    static PEP_440: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?ix)^\s*v?
            (?:(?P<epoch>[0-9]+)!)?
            (?P<release>[0-9]+(?:\.[0-9]+)*)
            (?:[-_.]?(?P<pre_l>alpha|a|beta|b|preview|pre|c|rc)[-_.]?(?P<pre_n>[0-9]+)?)?
            (?:-(?P<post_n1>[0-9]+)|[-_.]?(?P<post_l>post|rev|r)[-_.]?(?P<post_n2>[0-9]+)?)?
            (?:[-_.]?(?P<dev_l>dev)[-_.]?(?P<dev_n>[0-9]+)?)?
            (?:\+(?P<local>[a-z0-9]+(?:[-_.][a-z0-9]+)*))?
            \s*$",
        )
        .expect("the PEP 440 pattern is valid")
    });
    // A number without leading zeros; a missing number counts as 0.
    let number = |digits: Option<&str>| match digits.map(|d| d.trim_start_matches('0')) {
        None | Some("") => "0".to_owned(),
        Some(digits) => digits.to_owned(),
    };
    let Some(parts) = PEP_440.captures(version) else {
        return version.to_owned();
    };
    let text = |name: &str| parts.name(name).map(|m| m.as_str());
    let mut normalized = String::new();
    if let Some(epoch) = text("epoch").map(|epoch| number(Some(epoch)))
        && epoch != "0"
    {
        normalized.push_str(&epoch);
        normalized.push('!');
    }
    let release = text("release").expect("the pattern requires a release");
    normalized.push_str(
        &release
            .split('.')
            .map(|part| number(Some(part)))
            .collect::<Vec<_>>()
            .join("."),
    );
    if let Some(label) = text("pre_l") {
        normalized.push_str(match label.to_ascii_lowercase().as_str() {
            "a" | "alpha" => "a",
            "b" | "beta" => "b",
            _ => "rc",
        });
        normalized.push_str(&number(text("pre_n")));
    }
    if text("post_n1").is_some() || text("post_l").is_some() {
        normalized.push_str(".post");
        normalized.push_str(&number(text("post_n1").or(text("post_n2"))));
    }
    if text("dev_l").is_some() {
        normalized.push_str(".dev");
        normalized.push_str(&number(text("dev_n")));
    }
    if let Some(local) = text("local") {
        normalized.push('+');
        normalized.push_str(
            &local
                .split(['-', '_', '.'])
                .map(|part| {
                    if part.chars().all(|c| c.is_ascii_digit()) {
                        number(Some(part))
                    } else {
                        part.to_ascii_lowercase()
                    }
                })
                .collect::<Vec<_>>()
                .join("."),
        );
    }
    normalized
}

const PACKAGE: &str = "golem/";
const PREPARED: &str = "golem/_prepared/";

/// The SDK sources and verified prepared assets of a wheel.
pub struct Sdk {
    _dir: TempDir,
    sdk_dir: PathBuf,
    prepared: Prepared,
}

impl Sdk {
    /// The directory that contains the `golem` package.
    pub fn sdk_dir(&self) -> &Path {
        &self.sdk_dir
    }

    pub fn prepared(&self) -> &Prepared {
        &self.prepared
    }
}

/// Reads and verifies the SDK wheel at `wheel`.
pub async fn read_sdk_wheel(wheel: &Path) -> Result<Sdk> {
    read(wheel)
        .await
        .with_context(|| format!("cannot use the Python SDK wheel {}", wheel.display()))
}

async fn read(wheel: &Path) -> Result<Sdk> {
    let files = read_files(wheel).await?;
    let dist_info = dist_info(&files)?;
    verify_record(&files, &dist_info)?;

    let metadata = text(&files, &format!("{dist_info}METADATA"))?;
    let name = header(metadata, "Name")?;
    ensure!(
        name == DISTRIBUTION,
        "the wheel is `{name}`, not `{DISTRIBUTION}`"
    );
    let version = header(metadata, "Version")?;
    let sdk_version = sdk_version();
    ensure!(
        python_version(version) == sdk_version,
        "the wheel is {DISTRIBUTION} {version}, but this Golem CLI builds with \
         {DISTRIBUTION} {sdk_version}; depend on `{DISTRIBUTION}=={sdk_version}` and \
         update the lock file, or use the Golem CLI release that matches {version}"
    );

    let dir = tempfile::tempdir()?;
    let sdk_dir = dir.path().join("sdk");
    let prepared_dir = dir.path().join("prepared");
    for (name, bytes) in &files {
        let target = if let Some(relative) = name.strip_prefix(PREPARED) {
            prepared_dir.join(relative)
        } else if name.starts_with(PACKAGE) {
            sdk_dir.join(name)
        } else {
            continue;
        };
        fs::create_dir_all(target.parent().expect("a file path has a parent"))?;
        fs::write(&target, bytes)?;
    }
    let prepared = Prepared::read(&prepared_dir).context("the prepared assets are invalid")?;
    Ok(Sdk {
        _dir: dir,
        sdk_dir,
        prepared,
    })
}

async fn read_files(wheel: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let reader = ZipFileReader::new(wheel)
        .await
        .context("the wheel is not a ZIP archive")?;
    let mut files = BTreeMap::new();
    let mut folded = HashSet::new();
    for index in 0..reader.file().entries().len() {
        let entry = &reader.file().entries()[index];
        if entry.dir()? {
            continue;
        }
        let name = entry
            .filename()
            .as_str()
            .context("a file name is not UTF-8")?
            .to_string();
        ensure!(
            is_safe(&name),
            "the wheel contains the unsafe path `{name}`"
        );
        let mut bytes = Vec::new();
        reader
            .reader_with_entry(index)
            .await?
            .read_to_end_checked(&mut bytes)
            .await
            .with_context(|| format!("cannot read `{name}`"))?;
        // Names that differ only in case extract to one file on
        // case-insensitive file systems; `is_safe` admits only ASCII names.
        ensure!(
            folded.insert(name.to_ascii_lowercase()),
            "the wheel contains `{name}` twice, ignoring case"
        );
        files.insert(name, bytes);
    }
    Ok(files)
}

/// A relative path of portable file names, so that no two names extract to
/// one file and no name leaves the directory on Linux, macOS or Windows.
/// Every segment uses ASCII letters, digits and `._+-`, starts with a letter,
/// a digit or `_`, does not end in `.` and is not a Windows device name. This
/// excludes `.`, `..`, empty segments, drives such as `C:`, 8.3 short names
/// such as `x~1.py` and names that Windows trims, such as `x.py.`.
fn is_safe(name: &str) -> bool {
    name.split('/').all(|part| {
        let stem = part.split('.').next().unwrap_or(part).to_ascii_uppercase();
        let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.as_bytes()[3].is_ascii_digit());
        part.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
            && !part.ends_with('.')
            && !device
    })
}

fn dist_info(files: &BTreeMap<String, Vec<u8>>) -> Result<String> {
    let mut dirs: Vec<_> = files
        .keys()
        .filter_map(|name| name.split_once('/'))
        .map(|(dir, _)| dir)
        .filter(|dir| dir.ends_with(".dist-info"))
        .collect();
    dirs.dedup();
    match dirs.as_slice() {
        [dir] => Ok(format!("{dir}/")),
        [] => bail!("the wheel has no .dist-info directory"),
        _ => bail!("the wheel has more than one .dist-info directory"),
    }
}

/// Checks that `RECORD` lists every other file with its SHA-256 and size,
/// and only those files.
fn verify_record(files: &BTreeMap<String, Vec<u8>>, dist_info: &str) -> Result<()> {
    let record_name = format!("{dist_info}RECORD");
    let record = text(files, &record_name)?;
    let mut listed = BTreeMap::new();
    for line in record.lines().filter(|line| !line.is_empty()) {
        let mut fields = line.rsplitn(3, ',');
        let (size, hash, name) = (fields.next(), fields.next(), fields.next());
        let (Some(size), Some(hash), Some(name)) = (size, hash, name) else {
            bail!("RECORD has the malformed line `{line}`");
        };
        if name == record_name {
            continue;
        }
        let hash = hash
            .strip_prefix("sha256=")
            .ok_or_else(|| anyhow!("RECORD has no SHA-256 for `{name}`"))?;
        listed.insert(name, (hash, size));
    }
    for (name, bytes) in files {
        if *name == record_name {
            continue;
        }
        let (hash, size) = listed
            .remove(name.as_str())
            .ok_or_else(|| anyhow!("RECORD does not list `{name}`"))?;
        ensure!(
            URL_SAFE_NO_PAD.encode(Sha256::digest(bytes)) == hash
                && size == bytes.len().to_string(),
            "`{name}` does not match RECORD; the wheel is corrupt, so download it again"
        );
    }
    if let Some(name) = listed.keys().next() {
        bail!("RECORD lists `{name}`, which the wheel does not contain");
    }
    Ok(())
}

fn text<'a>(files: &'a BTreeMap<String, Vec<u8>>, name: &str) -> Result<&'a str> {
    let bytes = files
        .get(name)
        .ok_or_else(|| anyhow!("the wheel has no `{name}`"))?;
    std::str::from_utf8(bytes).with_context(|| format!("`{name}` is not UTF-8"))
}

fn header<'a>(metadata: &'a str, name: &str) -> Result<&'a str> {
    metadata
        .lines()
        .take_while(|line| !line.is_empty())
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        .ok_or_else(|| anyhow!("METADATA has no `{name}`"))
}

#[cfg(test)]
mod tests {
    use super::{is_safe, python_version};
    use test_r::test;

    #[test]
    fn python_versions_match_wheel_builds() {
        // The expected values are the versions that `packaging` 25.0 gives;
        // hatchling 1.33.0 wheels for the post-release and local cases have the
        // same versions in their file names.
        for (version, expected) in [
            ("0.0.0", "0.0.0"),
            ("1.6.4", "1.6.4"),
            ("1.6.4-rc3", "1.6.4rc3"),
            ("1.6.4-rc.2", "1.6.4rc2"),
            ("1.6.0-dev.1", "1.6.0.dev1"),
            ("2.0.0-alpha.1", "2.0.0a1"),
            ("2.0.0-beta", "2.0.0b0"),
            ("2.0.0-RC.01", "2.0.0rc1"),
            ("2.0.0-rc.1.dev.2", "2.0.0rc1.dev2"),
            ("2.0.0-pre.3", "2.0.0rc3"),
            ("2.0.0+build.1", "2.0.0+build.1"),
            ("1.7.0-1", "1.7.0.post1"),
            ("1.7.0-0", "1.7.0.post0"),
            ("1.7.0-post", "1.7.0.post0"),
            ("1.7.0-r1", "1.7.0.post1"),
            ("1.7.0-rev.2", "1.7.0.post2"),
            ("1.7.0-rc.1-1", "1.7.0rc1.post1"),
            ("1.7.0-rc.1.post.2", "1.7.0rc1.post2"),
            ("1.7.0-1.dev.3", "1.7.0.post1.dev3"),
            ("2.0.0+build.01", "2.0.0+build.1"),
            ("2.0.0+Build-007_x", "2.0.0+build.7.x"),
            // Not a PEP 440 version: hatchling rejects it, so it stays as is.
            ("1.6.0-rc2.2", "1.6.0-rc2.2"),
        ] {
            assert_eq!(python_version(version), expected, "{version}");
        }
    }

    #[test]
    fn unsafe_paths() {
        for safe in [
            "golem/__init__.py",
            "golem/py.typed",
            "golem_py_sdk-0.0.0.dist-info/RECORD",
            "golem_py_sdk-1.6.4rc2+build.1.dist-info/METADATA",
            "golem/_prepared/blobs/0a1b2c",
            "golem/console.py",
        ] {
            assert!(is_safe(safe), "{safe}");
        }
        for unsafe_ in [
            "../x",
            "/abs",
            "golem/../../x",
            "golem\\x.py",
            "./golem",
            "golem/./x.py",
            "golem//x.py",
            "golem/_prepared/C:/x",
            "golem/_prepared/C:x",
            "golem/x.py.",
            "golem/x.py ",
            "golem/_regist~1.py",
            "golem/NUL",
            "golem/con.txt",
            "golem/COM1.py",
            "golem/lpt9",
            "golem/é.py",
            ".dist-info/RECORD",
        ] {
            assert!(!is_safe(unsafe_), "{unsafe_}");
        }
    }
}
