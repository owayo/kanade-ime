//! Where Kanade's bundles are kept in the installation directory, and how the
//! staged bundle takes the place of the installed one.
//!
//! macOS discovers a directory in `~/Library/Input Methods` whose name ends in
//! `.app` as an input method. A staged or kept copy under such a name is a
//! second Kanade with the same identifier. Earlier installers staged under
//! one, seconds before they selected another input source. That is a
//! candidate for why the selection did not hold in an update; it has not been
//! confirmed on a Mac. Only the installed bundle therefore has a name that is
//! discovered. Nothing here is specific to macOS, so every host compiles and
//! tests it.

use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(super) struct Layout {
    identifier: fn(&Path) -> Result<String>,
    /// The installed bundle: the one name macOS may discover.
    pub(super) target: PathBuf,
    /// The copy of the new bundle, made before anything is stopped.
    staging: PathBuf,
    /// The bundle that the last update replaced.
    pub(super) previous: PathBuf,
    /// Whole bundles that earlier installers left under discovered names,
    /// and what each of them was.
    legacy: [(PathBuf, &'static str); 2],
}
impl Layout {
    pub(super) fn new(directory: &Path, identifier: fn(&Path) -> Result<String>) -> Self {
        Self {
            identifier,
            target: directory.join("Kanade.app"),
            staging: directory.join(".Kanade.next"),
            previous: directory.join(".Kanade.previous"),
            legacy: [
                (directory.join("Kanade.next.app"), "staged copy"),
                (directory.join("Kanade.previous.app"), "backup"),
            ],
        }
    }

    /// Checks the actual directory and bundle ID before an installer moves
    /// or removes it. A missing directory is expected on first install.
    fn existing_bundle(&self, path: &Path, role: &str) -> Result<bool> {
        let metadata = match fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            other => other?,
        };
        ensure!(
            metadata.is_dir(),
            "{} is not a bundle directory; inspect it before running the installer again",
            path.display()
        );
        let id = (self.identifier)(path).with_context(|| {
            format!("the {role} at {} cannot be identified; inspect it before running the installer again", path.display())
        })?;
        ensure!(
            super::kanade_bundle_id(&id),
            "the {role} belongs to a different application"
        );
        Ok(true)
    }

    /// Returns whether the installed bundle and its previous version exist.
    pub(super) fn check_target_and_backup(&self) -> Result<(bool, bool)> {
        Ok((
            self.existing_bundle(&self.target, "installed bundle")?,
            self.existing_bundle(&self.previous, "backup")?,
        ))
    }

    /// A previous update may have left either copy even without a target.
    /// An unrelated directory must not prevent cleanup of the other copy.
    pub(super) fn remove_copies(&self, dry_run: bool) -> Result<()> {
        for (path, role) in [(&self.previous, "backup"), (&self.staging, "staged copy")] {
            match self.existing_bundle(path, role) {
                Ok(true) if dry_run => println!("would remove {}", path.display()),
                Ok(true) => fs::remove_dir_all(path)
                    .with_context(|| format!("could not remove {}", path.display()))?,
                Ok(false) => {}
                Err(error) => eprintln!("kept {}: {error}", path.display()),
            }
        }
        Ok(())
    }

    /// Clears Kanade's leftover staging bundles and copies the new version.
    /// The installed and backup bundles stay in place until the handoff.
    pub(super) fn stage(&self, copy: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
        self.check_target_and_backup()?;
        for (bundle, what) in self
            .legacy
            .iter()
            .map(|(path, what)| (path, *what))
            .chain([(&self.staging, "staged copy")])
        {
            if self.existing_bundle(bundle, what)? {
                fs::remove_dir_all(bundle)?;
            }
        }
        if let Err(error) = copy(&self.staging) {
            // The destination was absent before this copy. Its incomplete
            // bundle may not yet have an identifier for the next run.
            let _ = fs::remove_dir_all(&self.staging);
            return Err(error);
        }
        Ok(())
    }

    /// Puts the staged bundle in place of the installed one, which becomes
    /// the backup. The earlier backup goes only now, with the update under
    /// way. If the staged bundle cannot be moved, the installed one is put
    /// back.
    pub(super) fn swap(&self) -> Result<()> {
        let (installed, backup) = self.check_target_and_backup()?;
        ensure!(
            self.existing_bundle(&self.staging, "staged copy")?,
            "the staged copy is missing"
        );
        if backup {
            fs::remove_dir_all(&self.previous)?;
        }
        if installed {
            fs::rename(&self.target, &self.previous)?;
        }
        if let Err(error) = fs::rename(&self.staging, &self.target) {
            if installed {
                fs::rename(&self.previous, &self.target)
                    .context("could not restore the previous bundle")?;
            }
            return Err(error.into());
        }
        Ok(())
    }

    /// Brings the replaced bundle back when the new one cannot be used.
    pub(super) fn roll_back(&self) -> Result<()> {
        let (installed, backup) = self.check_target_and_backup()?;
        if backup {
            if installed {
                fs::remove_dir_all(&self.target)?;
            }
            fs::rename(&self.previous, &self.target)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KANADE: &str = "dev.kanade.inputmethod.Kanade";

    /// An installation directory of its own for one test.
    struct Directory(PathBuf);
    impl Directory {
        fn new(test: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("xtask-bundles-{test}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn layout(&self) -> Layout {
            Layout::new(&self.0, identifier)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A directory standing for a bundle: its identifier where the real one
    /// has its property list, and a mark to tell the bundles apart.
    fn bundle(path: &Path, identifier: Option<&str>, mark: &str) {
        fs::create_dir_all(path.join("Contents")).unwrap();
        if let Some(identifier) = identifier {
            fs::write(path.join("Contents/Info.plist"), identifier).unwrap();
        }
        fs::write(path.join("mark"), mark).unwrap();
    }
    fn mark(path: &Path) -> String {
        fs::read_to_string(path.join("mark")).unwrap()
    }
    fn identifier(bundle: &Path) -> Result<String> {
        Ok(fs::read_to_string(bundle.join("Contents/Info.plist"))?)
    }
    /// The copy the installer makes with `ditto`.
    fn staged(mark: &'static str) -> impl FnOnce(&Path) -> Result<()> {
        move |staging| {
            assert!(!staging.exists(), "an earlier copy is removed first");
            bundle(staging, Some(KANADE), mark);
            Ok(())
        }
    }

    #[test]
    fn only_the_installed_bundle_has_a_name_that_macos_discovers() {
        let directory = Path::new("methods");
        let layout = Layout::new(directory, identifier);
        assert_eq!(layout.target, directory.join("Kanade.app"));
        for hidden in [&layout.staging, &layout.previous] {
            let name = hidden.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with('.') && !name.ends_with(".app"), "{name}");
            // Beside the installed bundle, so that a rename puts it in place.
            assert_eq!(hidden.parent(), Some(directory));
        }
        assert_ne!(layout.staging, layout.previous);
        // The names of earlier installers are discovered ones. They are only
        // ever removed.
        for (legacy, _) in &layout.legacy {
            assert!(legacy.to_str().unwrap().ends_with(".app"));
            assert_eq!(legacy.parent(), Some(directory));
            assert!(![&layout.target, &layout.staging, &layout.previous].contains(&legacy));
        }
    }

    #[test]
    fn uninstall_cleans_identified_copies_after_an_update_and_a_cancelled_handoff() {
        let dir = Directory::new("remove-copies");
        let layout = dir.layout();
        bundle(&layout.target, Some(KANADE), "original");
        layout.stage(staged("update")).unwrap();
        layout.swap().unwrap();
        layout.stage(staged("interrupted")).unwrap();
        fs::remove_dir_all(&layout.target).unwrap();
        layout.remove_copies(true).unwrap();
        assert_eq!(mark(&layout.previous), "original");
        assert_eq!(mark(&layout.staging), "interrupted");
        layout.remove_copies(false).unwrap();
        assert!(!layout.previous.exists() && !layout.staging.exists());
        layout.remove_copies(false).unwrap();
    }

    #[test]
    fn unknown_copies_are_kept_independently() {
        for other in [None, Some("com.example.Other")] {
            let dir = Directory::new("foreign-copy");
            let layout = dir.layout();
            bundle(&layout.previous, other, "foreign");
            bundle(&layout.staging, Some(KANADE), "staged");
            layout.remove_copies(false).unwrap();
            assert_eq!(mark(&layout.previous), "foreign");
            assert!(!layout.staging.exists());
        }
    }

    #[test]
    fn staging_removes_what_earlier_attempts_left_and_keeps_the_backup() {
        let directory = Directory::new("staging");
        let layout = directory.layout();
        let (old_staging, old_backup) = (&layout.legacy[0].0, &layout.legacy[1].0);
        bundle(&layout.target, Some(KANADE), "installed");
        bundle(&layout.previous, Some(KANADE), "previous");
        bundle(&layout.staging, Some(KANADE), "earlier staged bundle");
        bundle(old_staging, Some(KANADE), "old staging");
        bundle(old_backup, Some("dev.kanade.inputmethod"), "old backup");
        layout
            .stage(|staging| {
                // Nothing under a discovered name is left when the copy is made.
                assert!(!old_staging.exists() && !old_backup.exists());
                staged("new")(staging)
            })
            .unwrap();
        assert_eq!(mark(&layout.staging), "new");
        assert_eq!(mark(&layout.target), "installed");
        // Staging happens before the input source is handed over, and an
        // attempt that ends there keeps the backup of the earlier version.
        assert_eq!(mark(&layout.previous), "previous");
    }

    #[test]
    fn a_leftover_that_is_not_kanade_stops_the_installer() {
        let directory = Directory::new("foreign");
        let layout = directory.layout();
        let never = |_: &Path| -> Result<()> { panic!("must not stage") };
        for (index, message) in [
            (0, "the staged copy belongs to a different application"),
            (1, "the backup belongs to a different application"),
        ] {
            let other = &layout.legacy[index].0;
            // A related identifier still belongs to another application.
            bundle(other, Some("dev.kanade.inputmethod.Other"), "other");
            bundle(&layout.staging, None, "earlier copy");
            let error = layout.stage(never).unwrap_err();
            assert_eq!(error.to_string(), message);
            assert_eq!(mark(other), "other");
            assert_eq!(mark(&layout.staging), "earlier copy");
            fs::remove_dir_all(other).unwrap();
        }

        // A directory without an identifier is not known to be Kanade's
        // either. The message says what to do about it.
        let unknown = &layout.legacy[0].0;
        bundle(unknown, None, "unknown");
        let error = layout.stage(never).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(&unknown.display().to_string())
                && message.starts_with("the staged copy at ")
                && message.ends_with("inspect it before running the installer again"),
            "{message}"
        );
        assert_eq!(mark(unknown), "unknown");
    }

    #[test]
    fn a_foreign_hidden_directory_survives_and_a_failed_copy_can_be_retried() {
        let directory = Directory::new("incomplete");
        let layout = directory.layout();
        bundle(&layout.staging, None, "other");
        let error = layout.stage(staged("new")).unwrap_err();
        assert!(error.to_string().contains("cannot be identified"));
        assert_eq!(mark(&layout.staging), "other");
        fs::remove_dir_all(&layout.staging).unwrap();
        let error = layout
            .stage(|destination| {
                fs::create_dir(destination)?;
                anyhow::bail!("copy interrupted")
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "copy interrupted");
        layout.stage(staged("retry")).unwrap();
        assert_eq!(mark(&layout.staging), "retry");
    }

    #[test]
    fn the_swap_keeps_the_replaced_bundle_as_the_only_backup() {
        let directory = Directory::new("swap");
        let layout = directory.layout();
        bundle(&layout.previous, Some(KANADE), "1");
        bundle(&layout.target, Some(KANADE), "2");
        layout.stage(staged("3")).unwrap();
        assert_eq!(mark(&layout.previous), "1", "kept until the swap");
        layout.swap().unwrap();
        assert_eq!(mark(&layout.target), "3");
        assert_eq!(mark(&layout.previous), "2");
        assert!(!layout.staging.exists());

        // The new bundle cannot be used: the replaced one comes back.
        layout.roll_back().unwrap();
        assert_eq!(mark(&layout.target), "2");
        assert!(!layout.previous.exists());
    }

    #[test]
    fn staging_replacement_and_rollback_preserve_an_unrecognized_target_or_backup() {
        for foreign_target in [true, false] {
            for foreign_id in [None, Some("dev.kanade.inputmethod.Other")] {
                let directory = Directory::new("unrecognized");
                let layout = directory.layout();
                let (foreign, valid) = if foreign_target {
                    (&layout.target, &layout.previous)
                } else {
                    (&layout.previous, &layout.target)
                };
                bundle(foreign, foreign_id, "foreign");
                bundle(valid, Some(KANADE), "owned");
                bundle(&layout.staging, Some(KANADE), "staging");
                // The initial check runs before copying or handing off the
                // input source. Changes after that check must also be caught
                // by the operations that move or remove directories.
                assert!(layout.stage(|_| panic!("must not copy")).is_err());
                assert!(layout.swap().is_err());
                assert!(layout.roll_back().is_err());
                assert_eq!(mark(foreign), "foreign");
                assert_eq!(mark(valid), "owned");
                assert_eq!(mark(&layout.staging), "staging");
            }
        }
    }

    #[test]
    fn a_first_installation_has_nothing_to_keep() {
        let directory = Directory::new("first");
        let layout = directory.layout();
        layout.stage(staged("1")).unwrap();
        layout.swap().unwrap();
        assert_eq!(mark(&layout.target), "1");
        assert!(!layout.previous.exists() && !layout.staging.exists());
        // Without a replaced bundle there is nothing to bring back.
        layout.roll_back().unwrap();
        assert_eq!(mark(&layout.target), "1");
    }

    #[test]
    fn a_staged_bundle_that_cannot_be_moved_leaves_the_installed_one() {
        let directory = Directory::new("unmoved");
        let layout = directory.layout();
        bundle(&layout.previous, Some(KANADE), "1");
        bundle(&layout.target, Some(KANADE), "2");
        // Nothing was staged, so there is nothing to move into place.
        assert!(layout.swap().is_err());
        assert_eq!(mark(&layout.target), "2");
        assert_eq!(mark(&layout.previous), "1");
        assert!(!layout.staging.exists());
    }
}
