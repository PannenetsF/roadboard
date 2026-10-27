//! Private multiline drafts; only the caller commits edits through the daemon.

use std::io::Write;
use std::process::Command;

use crate::{RoadError, RoadResult};

pub(crate) struct Draft {
    file: tempfile::NamedTempFile,
    initial: String,
}

impl Draft {
    pub(crate) fn new(initial: &str) -> RoadResult<Self> {
        let mut file = tempfile::Builder::new()
            .prefix("roadboard-edit-")
            .suffix(".md")
            .tempfile()?;
        file.write_all(initial.as_bytes())?;
        file.flush()?;
        Ok(Self {
            file,
            initial: initial.into(),
        })
    }

    pub(crate) fn edit(&self) -> RoadResult<Option<String>> {
        self.edit_with(&editor_command(
            std::env::var("VISUAL").ok().as_deref(),
            std::env::var("EDITOR").ok().as_deref(),
        ))
    }

    fn edit_with(&self, editor: &str) -> RoadResult<Option<String>> {
        // EDITOR is a user-configured shell command (possibly quoted, with
        // flags). The draft path is a positional argument, never shell text.
        let status = Command::new("/bin/sh")
            .args(["-c", &format!("{editor} \"$@\""), "roadboard-editor"])
            .arg(self.file.path())
            .status()?;
        if !status.success() {
            return Err(RoadError::Other(format!(
                "editor exited with {status}; draft not applied"
            )));
        }
        let text = std::fs::read_to_string(self.file.path())?;
        Ok((text != self.initial).then_some(text))
    }
}

fn editor_command(visual: Option<&str>, editor: Option<&str>) -> String {
    visual
        .filter(|s| !s.trim().is_empty())
        .or_else(|| editor.filter(|s| !s.trim().is_empty()))
        .unwrap_or("nvim")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_prefers_visual_then_editor_then_nvim() {
        assert_eq!(editor_command(Some("nvim -f"), Some("vi")), "nvim -f");
        assert_eq!(editor_command(Some("  "), Some("vi")), "vi");
        assert_eq!(editor_command(None, Some("")), "nvim");
    }

    #[test]
    fn multiline_draft_round_trip_with_quoted_editor_and_flags() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("editor with spaces.sh");
        std::fs::write(
            &script,
            "test \"$1\" = --wait || exit 2\nprintf 'first line\\nsecond line\\n' > \"$2\"\n",
        )
        .unwrap();
        let draft = Draft::new("old description").unwrap();
        let command = format!("/bin/sh '{}' --wait", script.display());
        assert_eq!(
            draft.edit_with(&command).unwrap().unwrap(),
            "first line\nsecond line\n"
        );
    }

    #[test]
    fn unchanged_and_failed_edits_are_not_applied_and_drafts_are_removed() {
        let draft = Draft::new("keep me").unwrap();
        let path = draft.file.path().to_path_buf();
        assert!(draft.edit_with("/usr/bin/true").unwrap().is_none());
        assert!(draft.edit_with("/usr/bin/false").is_err());
        drop(draft);
        assert!(!path.exists());
    }

    #[test]
    fn draft_is_private_and_can_clear_a_note() {
        use std::os::unix::fs::PermissionsExt;
        let draft = Draft::new("old note").unwrap();
        assert_eq!(
            draft
                .file
                .as_file()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            draft.edit_with("/bin/sh -c ': > \"$1\"' editor").unwrap(),
            Some(String::new())
        );
    }
}
