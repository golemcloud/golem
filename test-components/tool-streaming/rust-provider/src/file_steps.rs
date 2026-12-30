//! File steps that a test gives as text, for the agent and for the tool `file-probe`.

use golem_rust::wasip3::filesystem::preopens::get_directories;
use golem_rust::wasip3::filesystem::types::{
    Descriptor, DescriptorFlags, DescriptorType, ErrorCode, OpenFlags, PathFlags,
};
use golem_rust::wasip3::wit_stream;
use std::fmt::Display;
use std::fs;

/// Runs the steps of `script`, which `;` separates, and gives their outcomes, separated by `;`.
///
/// A failed file step gives `error:<kind>`. `create-in <directory> <name>` opens the directory for
/// changes, and creates the file relative to its descriptor. `open <file>` opens a file for the
/// steps `stat-open` and `resize-open <size>`. The steps `p3-...` call WASI P3; the other file steps
/// use the standard library, which calls WASI P2. `p3-read <file>` starts a stream of the file, and
/// `p3-read-rest` gives the size of all its data. `hold <name>` waits at the promise
/// checkpoint `name`, `nest <script>` runs `script` in a nested call of the tool, with `|` in place
/// of `;`, and `trap` traps.
pub(crate) async fn run(
    script: &str,
    checkpoint: impl AsyncFn(&str),
    nested: impl AsyncFn(String) -> String,
) -> String {
    let mut outcomes = Vec::new();
    let mut opened = None;
    let mut stream = None;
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
            "open" => {
                opened = Some(open(first).await);
                "ok".to_string()
            }
            "stat-open" => outcome(of(&opened).0.metadata().map(|metadata| metadata.len())),
            "resize-open" => done(of(&opened).0.set_len(first.parse().expect("a size"))),
            "p3-stat" => p3_outcome(
                root()
                    .stat_at(PathFlags::empty(), relative(first))
                    .await
                    .map(|stat| match stat.type_ {
                        DescriptorType::Directory => "directory",
                        _ => "file",
                    }),
            ),
            "p3-stat-open" => p3_outcome(of(&opened).1.stat().await.map(|stat| stat.size)),
            "p3-resize-open" => {
                let size = first.parse().expect("a size");
                p3_outcome(of(&opened).1.set_size(size).await.map(|()| "ok"))
            }
            "p3-same-open" => {
                let file = &of(&opened).1;
                file.is_same_object(file).await.to_string()
            }
            "p3-write-open" => {
                p3_outcome(write_stream(&of(&opened).1, argument).await.map(|()| "ok"))
            }
            "p3-read" => {
                let (_, file) = open(first).await;
                let (data, _) = file.read_via_stream(0);
                stream = Some(data);
                "ok".to_string()
            }
            "p3-read-rest" => {
                let data = stream.take().expect("a step `p3-read` comes first");
                data.collect().await.len().to_string()
            }
            "mkdir" => done(fs::create_dir(first)),
            "remove" => done(fs::remove_file(first)),
            "rename" => done(fs::rename(first, second)),
            "link" => done(fs::hard_link(first, second)),
            #[allow(deprecated)]
            "symlink" => done(fs::soft_link(first, second)),
            "create-in" => p3_outcome(create_in(first, second).await.map(|()| "ok")),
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
    root()
        .open_at(
            PathFlags::empty(),
            relative(directory),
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

/// Opens the file through WASI P2 and through WASI P3.
async fn open(path: &str) -> (fs::File, Descriptor) {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open the file");
    let descriptor = root()
        .open_at(
            PathFlags::empty(),
            relative(path),
            OpenFlags::empty(),
            DescriptorFlags::READ | DescriptorFlags::WRITE,
        )
        .await
        .expect("open the file through WASI P3");
    (file, descriptor)
}

/// Replaces the start of the file.
async fn write_stream(file: &Descriptor, content: &str) -> Result<(), ErrorCode> {
    let (mut writer, data) = wit_stream::new::<u8>();
    let result = file.write_via_stream(data, 0);
    writer.write_all(content.as_bytes().to_vec()).await;
    drop(writer);
    result.await
}

fn of(opened: &Option<(fs::File, Descriptor)>) -> &(fs::File, Descriptor) {
    opened.as_ref().expect("a step `open` comes first")
}

fn root() -> Descriptor {
    get_directories().remove(0).0
}

fn relative(path: &str) -> String {
    path.trim_start_matches('/').to_string()
}

fn p3_outcome(result: Result<impl Display, ErrorCode>) -> String {
    match result {
        Ok(value) => value.to_string(),
        Err(error) => format!("error:{error:?}"),
    }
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
