// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use derive_more::Display;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::ops::Deref;
use std::str::FromStr;
use typed_path::Utf8UnixPathBuf;

/// A canonical, absolute, normalized file path.
/// Must be:
/// - absolute (start with '/')
/// - not contain ".." components
/// - not contain "." components
/// - use '/' as a separator
#[derive(Clone, Debug, Eq, PartialEq, PartialOrd, Ord, Hash, Display)]
pub struct CanonicalFilePath(Utf8UnixPathBuf);

impl CanonicalFilePath {
    pub fn from_abs_str(s: &str) -> Result<Self, String> {
        let buf: Utf8UnixPathBuf = s.into();
        if !buf.is_absolute() {
            return Err("Path must be absolute".to_string());
        }
        Ok(CanonicalFilePath(buf.normalize()))
    }

    pub fn from_rel_str(s: &str) -> Result<Self, String> {
        Self::from_abs_str(&format!("/{s}"))
    }

    pub fn from_either_str(s: &str) -> Result<Self, String> {
        if s.starts_with('/') {
            Self::from_abs_str(s)
        } else {
            Self::from_rel_str(s)
        }
    }

    pub fn as_path(&self) -> &Utf8UnixPathBuf {
        &self.0
    }

    pub fn as_abs_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn to_abs_string(&self) -> String {
        self.0.to_string()
    }

    pub fn to_rel_string(&self) -> String {
        self.0.strip_prefix("/").unwrap().to_string()
    }

    pub fn extend(&mut self, path: &str) -> Result<(), String> {
        self.0.push_checked(path).map_err(|e| e.to_string())
    }

    /// Whether the path is `/etc/<owner>`, or lies below it. Golem supplies the files there, so an
    /// agent type or a tool cannot have its own initial files in the directory with its name.
    pub fn is_in_config_directory_of(&self, owner: &str) -> bool {
        self.0
            .starts_with(Utf8UnixPathBuf::from("/etc").join(owner))
    }

    /// Whether the path is `/tmp/<tool>`, `/etc/<tool>` or `/mnt/<tool>`, or lies below one of
    /// them. A call of the tool has its own directories there, which hide the files of the agent.
    pub fn is_in_private_directory_of(&self, tool: &str) -> bool {
        ["/tmp", "/etc", "/mnt"]
            .iter()
            .any(|root| self.0.starts_with(Utf8UnixPathBuf::from(root).join(tool)))
    }

    /// Whether a file at the path is hidden from every call of `tool`. That is also a file at
    /// `/tmp`, `/etc` or `/mnt` itself, because a call has a directory there.
    pub fn is_file_hidden_from(&self, tool: &str) -> bool {
        matches!(self.as_abs_str(), "/tmp" | "/etc" | "/mnt")
            || self.is_in_private_directory_of(tool)
    }
}

impl Serialize for CanonicalFilePath {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        String::serialize(&self.to_string(), serializer)
    }
}

impl<'de> Deserialize<'de> for CanonicalFilePath {
    fn deserialize<D>(deserializer: D) -> Result<CanonicalFilePath, D::Error>
    where
        D: Deserializer<'de>,
    {
        let str = String::deserialize(deserializer)?;
        Self::from_abs_str(&str).map_err(serde::de::Error::custom)
    }
}

impl FromStr for CanonicalFilePath {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_either_str(s)
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinarySerializer for CanonicalFilePath {
    fn serialize<Output: desert_rust::BinaryOutput>(
        &self,
        context: &mut desert_rust::SerializationContext<Output>,
    ) -> desert_rust::Result<()> {
        desert_rust::BinarySerializer::serialize(&self.to_abs_string(), context)
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinaryDeserializer for CanonicalFilePath {
    fn deserialize(
        context: &mut desert_rust::DeserializationContext<'_>,
    ) -> desert_rust::Result<Self> {
        let s = <String as desert_rust::BinaryDeserializer>::deserialize(context)?;
        Self::from_abs_str(&s).map_err(|e| {
            desert_rust::Error::DeserializationFailure(format!("Invalid CanonicalFilePath: {e}"))
        })
    }
}

// ── ArchiveFilePath ──────────────────────────────────────────────────────────

/// A path inside an uploaded archive (the source side of a file mapping).
#[derive(Clone, Debug, Eq, PartialEq, PartialOrd, Ord, Hash, Display)]
pub struct ArchiveFilePath(pub CanonicalFilePath);

impl ArchiveFilePath {
    pub fn from_abs_str(s: &str) -> Result<Self, String> {
        CanonicalFilePath::from_abs_str(s).map(ArchiveFilePath)
    }

    pub fn from_rel_str(s: &str) -> Result<Self, String> {
        CanonicalFilePath::from_rel_str(s).map(ArchiveFilePath)
    }

    pub fn from_either_str(s: &str) -> Result<Self, String> {
        CanonicalFilePath::from_either_str(s).map(ArchiveFilePath)
    }
}

impl Deref for ArchiveFilePath {
    type Target = CanonicalFilePath;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Serialize for ArchiveFilePath {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ArchiveFilePath {
    fn deserialize<D>(deserializer: D) -> Result<ArchiveFilePath, D::Error>
    where
        D: Deserializer<'de>,
    {
        CanonicalFilePath::deserialize(deserializer).map(ArchiveFilePath)
    }
}

impl FromStr for ArchiveFilePath {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_either_str(s)
    }
}

// ── AgentFilePath ────────────────────────────────────────────────────────────

/// A path in an agent's filesystem (the deployed target side of a file mapping).
#[derive(Clone, Debug, Eq, PartialEq, PartialOrd, Ord, Hash, Display)]
pub struct AgentFilePath(pub CanonicalFilePath);

impl AgentFilePath {
    pub fn from_abs_str(s: &str) -> Result<Self, String> {
        CanonicalFilePath::from_abs_str(s).map(AgentFilePath)
    }

    pub fn from_rel_str(s: &str) -> Result<Self, String> {
        CanonicalFilePath::from_rel_str(s).map(AgentFilePath)
    }

    pub fn from_either_str(s: &str) -> Result<Self, String> {
        CanonicalFilePath::from_either_str(s).map(AgentFilePath)
    }
}

impl Deref for AgentFilePath {
    type Target = CanonicalFilePath;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Serialize for AgentFilePath {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AgentFilePath {
    fn deserialize<D>(deserializer: D) -> Result<AgentFilePath, D::Error>
    where
        D: Deserializer<'de>,
    {
        CanonicalFilePath::deserialize(deserializer).map(AgentFilePath)
    }
}

impl FromStr for AgentFilePath {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_either_str(s)
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinarySerializer for AgentFilePath {
    fn serialize<Output: desert_rust::BinaryOutput>(
        &self,
        context: &mut desert_rust::SerializationContext<Output>,
    ) -> desert_rust::Result<()> {
        desert_rust::BinarySerializer::serialize(&self.0, context)
    }
}

#[cfg(feature = "full")]
impl desert_rust::BinaryDeserializer for AgentFilePath {
    fn deserialize(
        context: &mut desert_rust::DeserializationContext<'_>,
    ) -> desert_rust::Result<Self> {
        <CanonicalFilePath as desert_rust::BinaryDeserializer>::deserialize(context)
            .map(AgentFilePath)
    }
}

// ── Escaped file paths ───────────────────────────────────────────────────────

/// The escaped form of the file path or file name `raw`, which a listing of an agent's files
/// gives and a read accepts: `\\` for a backslash, `\*` for an asterisk, `\n` and `\t`, and `\xNN`
/// with two lowercase hexadecimal digits for each byte of another control character and for each
/// byte that is not part of valid UTF-8. Every other character, `/` included, stays as it is.
pub fn escape_file_path(raw: &[u8]) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for chunk in raw.utf8_chunks() {
        for char in chunk.valid().chars() {
            match char {
                '\\' => escaped.push_str("\\\\"),
                '*' => escaped.push_str("\\*"),
                '\n' => escaped.push_str("\\n"),
                '\t' => escaped.push_str("\\t"),
                char if char.is_control() => {
                    for byte in char.encode_utf8(&mut [0; 4]).bytes() {
                        push_byte_escape(&mut escaped, byte);
                    }
                }
                char => escaped.push(char),
            }
        }
        for byte in chunk.invalid() {
            push_byte_escape(&mut escaped, *byte);
        }
    }
    escaped
}

/// The raw bytes of the escaped file path or file name `escaped`. `None` when `escaped` is not
/// what [`escape_file_path`] gives for any bytes, such as a bare `*`, `\x41` for `A` or `\x2f` for
/// `/`: each raw path has exactly one escaped form.
pub fn unescape_file_path(escaped: &str) -> Option<Vec<u8>> {
    let mut raw = Vec::with_capacity(escaped.len());
    let mut bytes = escaped.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            raw.push(byte);
            continue;
        }
        raw.push(match bytes.next()? {
            b'\\' => b'\\',
            b'*' => b'*',
            b'n' => b'\n',
            b't' => b'\t',
            b'x' => {
                let mut digit = || char::from(bytes.next()?).to_digit(16);
                (digit()? * 16 + digit()?) as u8
            }
            _ => return None,
        });
    }
    (escape_file_path(&raw) == escaped).then_some(raw)
}

fn push_byte_escape(escaped: &mut String, byte: u8) {
    use std::fmt::Write;
    write!(escaped, "\\x{byte:02x}").expect("writing to a String does not fail");
}

#[cfg(test)]
mod escape_tests {
    use super::{escape_file_path, unescape_file_path};
    use test_r::test;

    #[test]
    fn escape_gives_one_printable_form_for_each_name() {
        for (raw, escaped) in [
            (&b"/data/report.txt"[..], "/data/report.txt"),
            (b"/d/caf\xc3\xa9 +$%", "/d/caf\u{e9} +$%"),
            (b"a\\b", "a\\\\b"),
            (b"a*b.log", "a\\*b.log"),
            (b"*", "\\*"),
            (b"**", "\\*\\*"),
            (b"a\nb\tc", "a\\nb\\tc"),
            (b"\r\x00\x1b\x7f", "\\x0d\\x00\\x1b\\x7f"),
            ("a\u{85}b".as_bytes(), "a\\xc2\\x85b"),
            (b"a\xffb", "a\\xffb"),
            (b"a\xfeb", "a\\xfeb"),
            (b"\xc3", "\\xc3"),
            (b"\\x41", "\\\\x41"),
        ] {
            assert_eq!(escape_file_path(raw), escaped, "{raw:?}");
            assert_eq!(
                unescape_file_path(escaped).as_deref(),
                Some(raw),
                "{escaped:?}"
            );
        }
    }

    #[test]
    fn unescape_inverts_escape_for_every_byte() {
        for byte in 0..=u8::MAX {
            for raw in [vec![byte], vec![b'a', byte, b'\\', byte, b'*']] {
                let escaped = escape_file_path(&raw);
                assert_eq!(unescape_file_path(&escaped), Some(raw), "{escaped:?}");
            }
        }
    }

    #[test]
    fn unescape_refuses_every_form_that_escape_does_not_give() {
        for escaped in [
            "a*b",
            "*",
            "/d/**",
            "\\",
            "a\\",
            "\\q",
            "\\r",
            "\\x4",
            "\\x4g",
            "\\x41",
            "\\x0A",
            "\\x0a",
            "\\x09",
            "\\x2f",
            "a\\x2fb",
            "\\x2e\\x2e",
            "\\x5c",
            "\\x2a",
            "\\xc3\\xa9",
            "a\nb",
            "a\u{85}b",
        ] {
            assert_eq!(unescape_file_path(escaped), None, "{escaped:?}");
        }
    }
}
