use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::herdr_cli::{HerdrCli, wait_output};
use crate::model::{NodeKind, Tree};
use crate::paths::Paths;
use crate::{RoadError, RoadResult};

#[derive(Serialize)]
pub(crate) struct Attachment {
    key: String,
    name: String,
    size: u64,
    pub image: bool,
    #[serde(skip)]
    path: PathBuf,
}

fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp"
            )
        })
}

#[cfg(target_os = "macos")]
pub(crate) fn clipboard_image() -> RoadResult<tempfile::NamedTempFile> {
    save_image("function run(args) { savePNG($.NSPasteboard.generalPasteboard, args[0]) }")
}

#[cfg(target_os = "macos")]
fn save_image(entry: &str) -> RoadResult<tempfile::NamedTempFile> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|err| RoadError::other(err.to_string()))?
        .as_millis();
    let image = tempfile::Builder::new()
        .prefix(&format!("pasted-{timestamp}-"))
        .suffix(".png")
        .tempfile()?;
    let script = r#"
ObjC.import("AppKit")
function savePNG(board, path) {
    let png = board.dataForType($.NSPasteboardTypePNG)
    if (png.isNil()) {
        let data = board.dataForType($.NSPasteboardTypeTIFF)
        if (data.isNil()) data = board.dataForType("public.jpeg")
        if (data.isNil()) throw Error("No image on the clipboard")
        const bitmap = $.NSBitmapImageRep.imageRepWithData(data)
        if (bitmap.isNil()) throw Error("Cannot decode the clipboard image")
        png = bitmap.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $({}))
    }
    if (!png.length || !png.writeToFileAtomically(path, false)) throw Error("Cannot save the clipboard image")
}
"#;
    let result = wait_output(
        Command::new("/usr/bin/osascript")
            .args(["-l", "JavaScript", "-e", script, "-e", entry])
            .arg(image.path()),
        Duration::from_secs(10),
    )?;
    if !result.status.success() || image.as_file().metadata()?.len() == 0 {
        return Err(RoadError::other(format!(
            "Could not paste an image. Copy an image and try again. {}",
            result.stderr.trim()
        )));
    }
    Ok(image)
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn clipboard_image() -> RoadResult<tempfile::NamedTempFile> {
    Err(RoadError::other(
        "Clipboard images require macOS. Use --add instead.",
    ))
}

pub(crate) struct Library(PathBuf);

impl Library {
    pub fn new(paths: &Paths, roadmap: &Path) -> Self {
        let board = Sha256::digest(roadmap.as_os_str().as_encoded_bytes());
        Self(
            paths
                .data_dir
                .join("attachments")
                .join(format!("{board:x}")),
        )
    }

    fn directory(&self, id: &str) -> RoadResult<PathBuf> {
        if !crate::parser::is_valid_id(id) {
            return Err(RoadError::other("Invalid attachment task ID"));
        }
        let dir = self.0.join(id);
        if dir.is_symlink() || self.0.is_symlink() {
            return Err(RoadError::other("Unexpected attachment directory link"));
        }
        Ok(dir)
    }

    fn list(&self, id: &str) -> RoadResult<Vec<Attachment>> {
        let dir = self.directory(id)?;
        let mut files = Vec::new();
        if !dir.try_exists()? {
            return Ok(files);
        }
        for batch in fs::read_dir(dir)? {
            let batch = batch?;
            if !batch.file_type()?.is_dir() {
                continue;
            }
            for item in fs::read_dir(batch.path())? {
                let item = item?;
                if !item.file_type()?.is_file() {
                    return Err(RoadError::other(
                        "Unexpected non-file in attachment library",
                    ));
                }
                let path = item.path();
                let name = file_name(&path)?;
                let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
                files.push(Attachment {
                    key: format!("{digest:x}"),
                    name,
                    size: item.metadata()?.len(),
                    image: is_image(&path),
                    path,
                });
            }
        }
        files.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(files)
    }

    pub fn snapshot(&self, tree: &Tree) -> BTreeMap<String, Option<Vec<Attachment>>> {
        let mut result = BTreeMap::new();
        if matches!(self.0.try_exists(), Ok(false)) {
            return result;
        }
        for entry in tree.walk() {
            if entry.node.kind == NodeKind::Task
                && let Some(id) = &entry.node.id
            {
                let files = self.list(id.as_str()).ok();
                if !files.as_ref().is_some_and(Vec::is_empty) {
                    result.insert(id.as_str().to_owned(), files);
                }
            }
        }
        result
    }

    pub fn update(
        &self,
        id: &str,
        add: &[PathBuf],
        remove: Option<&str>,
    ) -> RoadResult<Vec<Attachment>> {
        let files = self.list(id)?;
        if let Some(key) = remove {
            if !add.is_empty() {
                return Err(RoadError::other("Add and remove files separately"));
            }
            let file = files.iter().find(|file| file.key == key).ok_or_else(|| {
                RoadError::Stale("Attachment no longer present. Refresh the board.".into())
            })?;
            fs::remove_file(&file.path)?;
            if let Some(parent) = file.path.parent() {
                let _ = fs::remove_dir(parent);
            }
        } else if !add.is_empty() {
            let dir = self.directory(id)?;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)?;
            let batch = tempfile::Builder::new()
                .prefix("files-")
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(&self.0)?;
            let mut names: HashSet<_> = files.iter().map(|file| file.name.clone()).collect();
            for source in add {
                let name = file_name(source)?;
                if !names.insert(name.clone()) {
                    return Err(RoadError::other(format!(
                        "{name} is already attached. Rename or remove it first."
                    )));
                }
                let mut input = open_regular(source)?;
                let mut output = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(batch.path().join(name))?;
                std::io::copy(&mut input, &mut output)?;
            }
            fs::rename(batch.path(), dir.join(batch.path().file_name().unwrap()))?;
            let _ = batch.keep();
        } else {
            return Ok(files);
        }
        self.list(id)
    }

    pub fn selected(&self, id: &str, keys: &[String]) -> RoadResult<Vec<Attachment>> {
        let files = self.list(id)?;
        if files.len() != keys.len() || files.iter().any(|file| !keys.contains(&file.key)) {
            return Err(RoadError::Stale(
                "Attachments changed. Refresh and review before sending.".into(),
            ));
        }
        Ok(files)
    }

    pub fn clear(&self, id: &str) -> RoadResult<()> {
        let dir = self.directory(id)?;
        if dir.try_exists()? {
            fs::remove_dir_all(dir)?;
        }
        Ok(())
    }
}

fn file_name(path: &Path) -> RoadResult<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(|| {
            RoadError::other("Choose a file with a valid name and no control characters")
        })
}

fn open_regular(path: &Path) -> RoadResult<File> {
    if !path.is_absolute() || !fs::symlink_metadata(path)?.is_file() {
        return Err(RoadError::other(format!(
            "Choose a regular file: {}",
            path.display()
        )));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(RoadError::other("Attachment is not a regular file"));
    }
    Ok(file)
}

const START: &str = r#"
umask 077
cd "$1"
test -f PROJECT.md
for dir in uploads uploads/roadboard; do
    test ! -L "$dir"
    test -d "$dir" || mkdir "$dir"
done
mktemp -d "uploads/roadboard/.$2-XXXXXXXXXX"
"#;

const APPEND: &str = r#"
umask 077
cd "$1"
test ! -L "$2"
if [ "$3" = 0 ]; then
    test ! -e "$2"
else
    test "$(wc -c < "$2" | tr -d ' ')" = "$3"
fi
cat >> "$2"
if [ -n "$4" ]; then
    if command -v sha256sum >/dev/null; then
        digest=$(sha256sum < "$2")
    else
        digest=$(shasum -a 256 < "$2")
    fi
    test "${digest%% *}" = "$4"
fi
"#;

struct Receiver<'a> {
    herdr: &'a HerdrCli,
    deadline: Instant,
}

impl Receiver<'_> {
    fn run(&self, script: &str, args: &[&str], input: Option<File>) -> RoadResult<String> {
        let timeout = self
            .deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(65));
        if timeout.is_zero() {
            return Err(RoadError::other("Attachment transfer timed out"));
        }
        let mut command = if let Some(machine) = &self.herdr.machine {
            let mut command = self.herdr.hc_command();
            command.args(["exec", "--on", machine, "--timeout", "60"]);
            if input.is_some() {
                command.arg("-i");
            }
            command.args(["--", "sh"]);
            command
        } else {
            Command::new("sh")
        };
        command.args(["-eu", "-c", script, "--"]).args(args);
        command.stdin(input.map(Stdio::from).unwrap_or_else(Stdio::null));
        let output = wait_output(&mut command, timeout)?;
        if !output.status.success() {
            return Err(RoadError::other(format!(
                "Could not transfer or verify attachments ({}). {}",
                output.status,
                output.stderr.trim()
            )));
        }
        Ok(output.stdout.trim_end_matches('\n').to_string())
    }

    fn write(&self, dir: &str, file: &Attachment) -> RoadResult<()> {
        let mut source = open_regular(&file.path)?;
        let mut offset = 0;
        let mut digest = Sha256::new();
        loop {
            let mut chunk = tempfile::tempfile()?;
            let length = (file.size - offset).min(6 * 1024 * 1024);
            let mut bytes = vec![0; length as usize];
            source.read_exact(&mut bytes)?;
            digest.update(&bytes);
            chunk.write_all(&bytes)?;
            chunk.rewind()?;
            let last = offset + length == file.size;
            let checksum = if last {
                format!("{:x}", digest.clone().finalize())
            } else {
                String::new()
            };
            self.run(
                APPEND,
                &[dir, &file.name, &offset.to_string(), &checksum],
                Some(chunk),
            )?;
            if last {
                return Ok(());
            }
            offset += length;
        }
    }
}

pub(crate) fn deliver(
    herdr: &HerdrCli,
    project: &str,
    id: &str,
    files: &[Attachment],
) -> RoadResult<Vec<String>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    if !crate::parser::is_valid_id(id) || !Path::new(project).is_absolute() {
        return Err(RoadError::other("Invalid attachment destination"));
    }
    let receiver = Receiver {
        herdr,
        deadline: Instant::now() + Duration::from_secs(240),
    };
    let staging = receiver.run(START, &[project, id], None)?;
    let prefix = format!("uploads/roadboard/.{id}-");
    let suffix = staging
        .strip_prefix(&prefix)
        .filter(|part| part.len() == 10 && part.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .ok_or_else(|| RoadError::other("Invalid attachment staging directory"))?;
    let dir = format!("{project}/{staging}");
    let destination = format!("{project}/uploads/roadboard/{id}-{suffix}");
    let upload = files.iter().try_for_each(|file| receiver.write(&dir, file));
    if let Err(error) = upload.and_then(|_| {
        receiver.run(
            r#"test ! -e "$2" && test ! -L "$2" && mv "$1" "$2""#,
            &[&dir, &destination],
            None,
        )
    }) {
        let cleanup = Receiver {
            herdr,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        let _ = cleanup.run(r#"rm -r "$1""#, &[&dir], None);
        return Err(error);
    }
    Ok(files
        .iter()
        .map(|file| format!("{destination}/{}", file.name))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn clipboard_image_is_saved_as_a_private_temporary_png() {
        let image = save_image(
            r#"
function run(args) {
    const board = $.NSPasteboard.pasteboardWithUniqueName
    try {
        const png = $.NSData.alloc.initWithBase64EncodedStringOptions(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=", 0)
        const bitmap = $.NSBitmapImageRep.imageRepWithData(png)
        board.setDataForType(bitmap.TIFFRepresentation, $.NSPasteboardTypeTIFF)
        savePNG(board, args[0])
    } finally {
        board.releaseGlobally
    }
}
"#,
        )
        .unwrap();
        let path = image.path().to_owned();
        assert!(is_image(&path));
        assert!(fs::read(&path).unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        drop(image);
        assert!(!path.exists());
    }

    #[test]
    fn local_delivery_is_scoped_and_each_send_gets_an_independent_copy() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let library = Library(root.join("library"));
        let project = root.join("a project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("PROJECT.md"), "Project").unwrap();
        let names = ["--empty.txt", "中文 & notes.md"];
        let sources = names.map(|name| root.join(name));
        fs::write(&sources[0], "").unwrap();
        fs::write(&sources[1], "original").unwrap();
        let files = library.update("r1", &sources, None).unwrap();
        assert!(library.list("r2").unwrap().is_empty());
        assert!(library.selected("r1", &[]).is_err());
        let keys: Vec<_> = files.iter().map(|file| file.key.clone()).collect();
        fs::remove_file(&sources[1]).unwrap();
        let reviewed = library.selected("r1", &keys).unwrap();
        let send = || {
            deliver(
                &HerdrCli::new("hc"),
                project.to_str().unwrap(),
                "r1",
                &reviewed,
            )
            .unwrap()
        };
        let first = send();
        assert_eq!(fs::metadata(&first[0]).unwrap().len(), 0);
        fs::write(&first[1], "edited").unwrap();
        let second = send();
        assert_ne!(first, second);
        assert_eq!(fs::read_to_string(&first[1]).unwrap(), "edited");
        assert_eq!(fs::read_to_string(&second[1]).unwrap(), "original");
        assert!(library.update("r2", &[], Some(&keys[0])).is_err());
        let remaining = library.update("r1", &[], Some(&keys[0])).unwrap();
        assert_eq!(remaining.len(), 1);
        assert!(sources[0].exists());
        assert!(library.selected("r1", &keys).is_err());
        assert!(Path::new(&first[0]).is_file());
    }

    #[test]
    fn unreadable_files_block_only_the_affected_issue() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let library = Library(root.join("library"));
        let source = root.join("file.md");
        fs::write(&source, "doc").unwrap();
        let files = library
            .update("r1", std::slice::from_ref(&source), None)
            .unwrap();
        library
            .update("r2", std::slice::from_ref(&source), None)
            .unwrap();
        let stored = &files[0].path;
        assert_eq!(
            fs::metadata(stored).unwrap().permissions().mode() & 0o077,
            0
        );
        fs::remove_file(stored).unwrap();
        std::os::unix::fs::symlink(&source, stored).unwrap();
        let tree = crate::parser::parse("## Work\n- [ ] One  [[r1]]\n- [ ] Two  [[r2]]\n");
        let snapshot = library.snapshot(&tree);
        assert!(snapshot["r1"].is_none());
        assert_eq!(snapshot["r2"].as_ref().unwrap()[0].name, "file.md");
        assert!(library.selected("r1", &[]).is_err());
    }

    #[test]
    fn invalid_batches_leave_no_files_and_uploads_cannot_escape_the_project() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path();
        let library = Library(root.join("library"));
        let source = root.join("PROJECT.md");
        fs::write(&source, "doc").unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        for invalid in [root.to_owned(), source.clone(), link, root.join("missing")] {
            assert!(
                library
                    .update("r1", &[source.clone(), invalid], None)
                    .is_err()
            );
            assert!(library.list("r1").unwrap().is_empty());
        }
        assert!(library.clear("../").is_err());
        let files = library.update("r1", &[source], None).unwrap();
        std::os::unix::fs::symlink(root.join("library"), root.join("uploads")).unwrap();
        assert!(deliver(&HerdrCli::new("hc"), root.to_str().unwrap(), "r1", &files).is_err());
        assert!(!root.join("library/roadboard").exists());
    }
}
