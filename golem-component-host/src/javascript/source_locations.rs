// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1 (http://license.golem.cloud/LICENSE).

//! Source files and lines of the stack frames in a failed JavaScript pre-initialization.

use camino::Utf8Path;
use sourcemap::DecodedMap;
use std::fmt::{Display, Formatter};
use std::path::{Component, Path, PathBuf};

/// The name of the guest module that holds the bundled application.
const APPLICATION_MODULE: &str = "user";

/// A bundled application module, `main.js`, and its source map next to it, `main.js.map`.
pub(super) struct BundledModule<'a> {
    pub path: &'a Utf8Path,
    pub source: &'a str,
    /// Application sources are named relative to this directory.
    pub app_root: &'a Path,
}

pub(super) struct ResolvedDiagnostic {
    /// The diagnostic with source positions in the frames of the application module.
    pub text: String,
    /// The innermost frame in the application's own sources, or else the innermost resolved frame.
    pub location: Option<String>,
}

struct SourceLocation {
    file: String,
    line: u32,
    column: u32,
    in_application: bool,
}

impl Display for SourceLocation {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}:{}", self.file, self.line, self.column)
    }
}

impl BundledModule<'_> {
    /// Replaces the bundle positions in the stack frames of `diagnostic`. It reads the source map
    /// only when there are such frames. Without a usable map, the positions stay and a note says
    /// what they refer to.
    pub fn resolve(&self, diagnostic: &str) -> ResolvedDiagnostic {
        if !diagnostic
            .lines()
            .any(|line| ApplicationFrame::parse(line).is_some())
        {
            return ResolvedDiagnostic {
                text: diagnostic.to_string(),
                location: None,
            };
        }
        let map_path = self.path.with_added_extension("map");
        let map = std::fs::read(&map_path)
            .map_err(|error| error.to_string())
            .and_then(|map| sourcemap::decode_slice(&map).map_err(|error| error.to_string()));
        let map = match map {
            Ok(map) => map,
            Err(error) => {
                return ResolvedDiagnostic {
                    text: format!(
                        "{diagnostic}\nnote: `{APPLICATION_MODULE}` positions refer to the bundle \
                         {}. Its source map {map_path} cannot be read, so the source files are \
                         unknown: {error}",
                        self.path
                    ),
                    location: None,
                };
            }
        };

        let mut first_location = None;
        let mut application_location = None;
        let lines: Vec<_> = diagnostic
            .lines()
            .map(|line| {
                let resolved = ApplicationFrame::parse(line)
                    .and_then(|frame| Some((self.location(&map, &frame)?, frame)));
                let Some((location, frame)) = resolved else {
                    return line.to_string();
                };
                let position = location.to_string();
                let line = format!("{}{position}{}", frame.before, frame.after);
                if location.in_application {
                    application_location.get_or_insert_with(|| position.clone());
                }
                first_location.get_or_insert(position);
                line
            })
            .collect();
        ResolvedDiagnostic {
            text: lines.join("\n"),
            location: application_location.or(first_location),
        }
    }

    fn location(&self, map: &DecodedMap, frame: &ApplicationFrame<'_>) -> Option<SourceLocation> {
        let line = frame.line.checked_sub(1)?;
        // The engine counts columns in bytes and source maps count them in UTF-16 code units.
        let text = self.source.split('\n').nth(line as usize)?.as_bytes();
        let before = text.get(..frame.column.checked_sub(1)? as usize)?;
        let column = String::from_utf8_lossy(before).encode_utf16().count();
        let token = map.lookup_token(line, column.try_into().ok()?)?;
        if token.get_dst_line() != line {
            return None;
        }
        let (file, in_application) = self.source_file(token.get_source()?);
        Some(SourceLocation {
            file,
            line: token.get_src_line() + 1,
            column: token.get_src_col() + 1,
            in_application,
        })
    }

    /// The displayed name of a source in the map, and whether it belongs to the application.
    fn source_file(&self, source: &str) -> (String, bool) {
        // Bundler plugins mark generated modules with a NUL character.
        if source.contains('\0') {
            return (source.replace('\0', ""), false);
        }
        let directory = self.path.parent().unwrap_or(Utf8Path::new(""));
        let absolute = std::path::absolute(directory.as_std_path().join(source))
            .unwrap_or_else(|_| directory.as_std_path().join(source));
        let path = normalize(&absolute);
        let displayed = |path: &Path| path.to_string_lossy().replace('\\', "/");
        // An installed package is named the same wherever the package manager stores it.
        let full = displayed(&path);
        if let Some(index) = full.rfind("/node_modules/") {
            return (full[index + 1..].to_string(), false);
        }
        // The bundler can see the application under its real path.
        let roots = [
            std::path::absolute(self.app_root).ok(),
            self.app_root.canonicalize().ok(),
        ];
        for root in roots.into_iter().flatten() {
            if let Ok(relative) = path.strip_prefix(normalize(&root)) {
                return (displayed(relative), true);
            }
        }
        (full, false)
    }
}

/// Resolves `.` and `..` without file system access: the source may not exist any more.
fn normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component),
        }
    }
    normalized
}

/// A stack frame line of the application module: `at user:1:20` or `at load (user:1:20)`.
struct ApplicationFrame<'a> {
    before: &'a str,
    line: u32,
    column: u32,
    after: &'a str,
}

impl<'a> ApplicationFrame<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let location = text.trim_end();
        let location = location.strip_suffix(')').unwrap_or(location);
        let (rest, column) = location.rsplit_once(':')?;
        let (rest, line) = rest.rsplit_once(':')?;
        let before = rest.strip_suffix(APPLICATION_MODULE)?;
        let frame = before.trim_start();
        if frame != "at " && !(frame.starts_with("at ") && frame.ends_with(" (")) {
            return None;
        }
        Some(Self {
            before,
            line: line.parse().ok()?,
            column: column.parse().ok()?,
            after: &text[location.len()..],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;
    use sourcemap::SourceMapBuilder;
    use test_r::test;

    /// A bundle in `<app>/golem-temp/dist` whose map holds `(column in UTF-16 units, source, line)`.
    struct Fixture {
        directory: tempfile::TempDir,
        module: Utf8PathBuf,
        source: String,
    }

    impl Fixture {
        fn new(source: &str, tokens: &[(u32, &str, u32)]) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let dist = Utf8Path::from_path(directory.path())
                .unwrap()
                .join("golem-temp/dist");
            std::fs::create_dir_all(&dist).unwrap();
            let mut map = SourceMapBuilder::new(None);
            for (column, file, line) in tokens {
                map.add(0, *column, line - 1, 2, Some(*file), None, false);
            }
            let module = dist.join("main.js");
            let file = std::fs::File::create(dist.join("main.js.map")).unwrap();
            map.into_sourcemap().to_writer(file).unwrap();
            Self {
                directory,
                module,
                source: source.to_string(),
            }
        }

        fn resolve(&self, diagnostic: &str) -> ResolvedDiagnostic {
            BundledModule {
                path: &self.module,
                source: &self.source,
                app_root: self.directory.path(),
            }
            .resolve(diagnostic)
        }
    }

    #[test]
    fn application_frame_is_preferred_to_the_package_that_failed() {
        let fixture = Fixture::new(
            "check();settings();",
            &[
                (0, "../../../elsewhere/node_modules/checks/lib/index.js", 12),
                (8, "../../src/settings.ts", 7),
            ],
        );
        let resolved = fixture.resolve(
            "TypeError: at user:1:1\n    at check (user:1:1)\n    at user:1:9\n    at load (native)",
        );
        assert_eq!(
            resolved.text,
            "TypeError: at user:1:1\n    at check (node_modules/checks/lib/index.js:12:3)\n    \
             at src/settings.ts:7:3\n    at load (native)"
        );
        assert_eq!(resolved.location.as_deref(), Some("src/settings.ts:7:3"));

        let resolved = fixture.resolve("    at check (user:1:1)");
        assert_eq!(
            resolved.location.as_deref(),
            Some("node_modules/checks/lib/index.js:12:3")
        );
    }

    #[test]
    fn byte_columns_after_non_ascii_text_find_the_mapped_call() {
        // The engine counts 12 bytes before `b`, the map 9 UTF-16 units.
        let source = "a('😀é');b()";
        let fixture = Fixture::new(
            source,
            &[(0, "../../src/a.ts", 1), (9, "../../src/b.ts", 2)],
        );
        let column = source.find("b()").unwrap() + 1;
        assert_eq!(column, 13);
        let resolved = fixture.resolve(&format!("at user:1:{column}"));
        assert_eq!(resolved.text, "at src/b.ts:2:3");
        let resolved = fixture.resolve(&format!("at user:1:{}", column - 1));
        assert_eq!(resolved.text, "at src/a.ts:1:3");
    }

    #[test]
    fn positions_outside_the_map_stay_as_reported() {
        let fixture = Fixture::new("a();", &[(2, "../../src/a.ts", 1)]);
        for frame in ["at user:1:1", "at user:9:1", "at user:1:99", "at user:0:0"] {
            let resolved = fixture.resolve(frame);
            assert_eq!(resolved.text, frame);
            assert_eq!(resolved.location, None);
        }
    }
}
