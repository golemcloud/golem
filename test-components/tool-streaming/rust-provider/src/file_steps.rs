//! File steps that a test gives as text, for the agent and for the tool `file-probe`.

use golem_rust::wasip3::filesystem::preopens::get_directories;
use golem_rust::wasip3::filesystem::types::{DescriptorFlags, ErrorCode, OpenFlags, PathFlags};
use std::fmt::Display;
use std::fs;

/// Runs the steps of `script`, which `;` separates, and gives their outcomes, separated by `;`.
///
/// A failed file step gives `error:<kind>`. `create-in <directory> <name>` opens the directory for
/// changes, and creates the file relative to its descriptor. `hold <name>` waits at the promise
/// checkpoint `name`, `nest <script>` runs `script` in a nested call of the tool, with `|` in place
/// of `;`, and `trap` traps.
pub(crate) async fn run(
    script: &str,
    checkpoint: impl AsyncFn(&str),
    nested: impl AsyncFn(String) -> String,
) -> String {
    let mut outcomes = Vec::new();
    for step in script
        .split(';')
        .map(str::trim)
        .filter(|step| !step.is_empty())
    {
        let (kind, argument) = step.split_once(' ').unwrap_or((step, ""));
        let (first, second) = argument.split_once(' ').unwrap_or((argument, ""));
        outcomes.push(match kind {
            "write" => done(fs::write(first, second)),
            "fill" => {
                let size = second.parse().expect("fill has a size");
                done(fs::write(first, vec![b'x'; size]))
            }
            "read" => outcome(fs::read_to_string(first)),
            "list" => outcome(fs::read_dir(first).and_then(|entries| {
                let mut names = entries
                    .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
                    .collect::<std::io::Result<Vec<_>>>()?;
                names.sort();
                Ok(names.join(","))
            })),
            "stat" => outcome(fs::metadata(first).map(|metadata| {
                if metadata.is_dir() {
                    "directory"
                } else {
                    "file"
                }
            })),
            "mkdir" => done(fs::create_dir(first)),
            "remove" => done(fs::remove_file(first)),
            "rename" => done(fs::rename(first, second)),
            "link" => done(fs::hard_link(first, second)),
            #[allow(deprecated)]
            "symlink" => done(fs::soft_link(first, second)),
            "create-in" => match create_in(first, second).await {
                Ok(()) => "ok".to_string(),
                Err(error) => format!("error:{error:?}"),
            },
            "env" => std::env::var(first).unwrap_or_else(|_| "unset".to_string()),
            "hold" => {
                checkpoint(first).await;
                "ok".to_string()
            }
            "nest" => format!("[{}]", nested(argument.replace('|', ";")).await),
            "trap" => panic!("the script traps"),
            _ => panic!("unknown step {step}"),
        });
    }
    outcomes.join(";")
}

/// The standard library opens no directory for changes, so this uses WASI itself.
async fn create_in(directory: &str, name: &str) -> Result<(), ErrorCode> {
    let (root, _) = get_directories().remove(0);
    root.open_at(
        PathFlags::empty(),
        directory.trim_start_matches('/').to_string(),
        OpenFlags::DIRECTORY,
        DescriptorFlags::READ | DescriptorFlags::MUTATE_DIRECTORY,
    )
    .await?
    .open_at(
        PathFlags::empty(),
        name.to_string(),
        OpenFlags::CREATE,
        DescriptorFlags::WRITE,
    )
    .await?;
    Ok(())
}

fn done(result: std::io::Result<()>) -> String {
    outcome(result.map(|()| "ok"))
}

fn outcome(result: std::io::Result<impl Display>) -> String {
    match result {
        Ok(value) => value.to_string(),
        Err(error) => format!("error:{:?}", error.kind()),
    }
}
