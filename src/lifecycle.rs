//! Cargo-managed CLI lifecycle. Every mutation is scoped to the current installation.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use semver::Version;
use serde::Deserialize;
use serde_json::Value;
use tokio::process::Command;

#[derive(Debug)]
pub struct CliInstallation {
    pub root: PathBuf,
}

impl CliInstallation {
    pub fn current() -> Result<Self> {
        Self::from_executable(&std::env::current_exe().context("locate running executable")?)
    }

    pub fn from_executable(executable: &Path) -> Result<Self> {
        let bin = executable
            .parent()
            .context("executable has no parent directory")?;
        let root = bin
            .parent()
            .context("executable has no installation root")?;
        if bin.file_name().is_none_or(|name| name != "bin") {
            bail!(
                "CLI lifecycle requires a Cargo installation. Install with `cargo install dessa --locked`, then run its installed executable."
            );
        }
        let receipt = root.join(".crates2.json");
        let metadata: Value = serde_json::from_slice(&std::fs::read(&receipt)
            .with_context(|| format!("No Cargo installation receipt at {}; use your package manager for this executable", receipt.display()))?)
            .context("invalid Cargo installation receipt")?;
        let binary_name = format!("dessa{}", std::env::consts::EXE_SUFFIX);
        let installed = metadata
            .get("installs")
            .and_then(Value::as_object)
            .is_some_and(|entries| {
                entries.iter().any(|(name, entry)| {
                    name.starts_with("dessa ")
                        && entry
                            .get("bins")
                            .and_then(Value::as_array)
                            .is_some_and(|bins| {
                                bins.iter()
                                    .any(|bin| bin.as_str() == Some(binary_name.as_str()))
                            })
                })
            });
        if !installed {
            bail!(
                "Cargo receipt does not own this dessa executable; refusing to modify an unmanaged installation"
            );
        }
        let expected = bin.join(binary_name);
        if executable.canonicalize()? != expected.canonicalize()? {
            bail!("running executable does not match the Cargo-managed dessa binary");
        }
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    pub async fn update(&self) -> Result<()> {
        #[derive(Deserialize)]
        struct CrateResponse {
            #[serde(rename = "crate")]
            package: Package,
        }
        #[derive(Deserialize)]
        struct Package {
            max_stable_version: String,
        }

        let client = reqwest::Client::builder()
            .user_agent(concat!("dessa/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .build()?;
        let response = client
            .get("https://crates.io/api/v1/crates/dessa")
            .send()
            .await?
            .error_for_status()
            .context("look up published dessa version on crates.io")?
            .json::<CrateResponse>()
            .await?;
        let latest = Version::parse(&response.package.max_stable_version)?;
        let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
        if latest <= current {
            eprintln!("dessa {current} is current (registry: {latest})");
            return Ok(());
        }
        self.run_cargo(&[
            "install",
            "--locked",
            "--force",
            "--registry",
            "crates-io",
            "--version",
            &latest.to_string(),
            "dessa",
        ])
        .await
    }

    pub async fn uninstall(&self) -> Result<()> {
        self.run_cargo(&["uninstall", "dessa"]).await
    }

    async fn run_cargo(&self, args: &[&str]) -> Result<()> {
        // Cargo replaces or deletes its tracked filename. On Windows, keep the
        // running image under another name and leave an unlocked copy for Cargo.
        #[cfg(windows)]
        let mut image = RunningImage::prepare(&self.root.join("bin/dessa.exe"))?;
        let mut command = Command::new("cargo");
        command
            .args(args)
            .arg("--root")
            .arg(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        let result = command
            .status()
            .await
            .context("run Cargo; install Rust/Cargo or use your system package manager")
            .and_then(|status| {
                if !status.success() {
                    bail!("cargo {} failed with {status}", args[0]);
                }
                Ok(())
            });
        #[cfg(windows)]
        {
            match result {
                Ok(()) => image.finish(),
                Err(error) => {
                    if let Err(restore_error) = image.restore() {
                        return Err(error.context(format!(
                            "restoring the previous CLI also failed: {restore_error:#}"
                        )));
                    }
                    Err(error)
                }
            }
        }
        #[cfg(not(windows))]
        result
    }
}

#[cfg(any(windows, test))]
struct RunningImage {
    original: PathBuf,
    retired: PathBuf,
    restore_on_drop: bool,
}

#[cfg(any(windows, test))]
impl RunningImage {
    fn prepare(original: &Path) -> Result<Self> {
        let retired =
            original.with_file_name(format!(".dessa-{}.retired.exe", uuid::Uuid::new_v4()));
        std::fs::rename(original, &retired).context("move the running CLI aside for Cargo")?;
        let mut image = Self {
            original: original.to_owned(),
            retired,
            restore_on_drop: true,
        };
        // An actual copy keeps the CLI usable while an update compiles. Cargo
        // uninstall also requires all receipt-owned filenames to exist.
        if let Err(error) = std::fs::copy(&image.retired, &image.original) {
            let error = anyhow::Error::new(error).context("copy the current CLI for Cargo");
            if let Err(restore_error) = image.restore() {
                return Err(error.context(format!(
                    "restoring the previous CLI also failed: {restore_error:#}"
                )));
            }
            return Err(error);
        }
        Ok(image)
    }

    fn restore(&mut self) -> Result<()> {
        if !self.restore_on_drop {
            return Ok(());
        }
        match std::fs::remove_file(&self.original) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("remove unsuccessful CLI replacement"),
        }
        std::fs::rename(&self.retired, &self.original)
            .context("restore the previous CLI executable")?;
        self.restore_on_drop = false;
        Ok(())
    }

    #[cfg(windows)]
    fn finish(mut self) -> Result<()> {
        // Cargo's operation and its receipts are already complete. A cleanup
        // failure must never put the retired executable back into that state.
        self.restore_on_drop = false;
        self_replace::self_delete_at(&self.retired)
            .context("Cargo completed successfully, but retired Windows image cleanup could not be scheduled")
    }
}

#[cfg(any(windows, test))]
impl Drop for RunningImage {
    fn drop(&mut self) {
        if self.restore_on_drop
            && let Err(error) = self.restore()
        {
            tracing::error!(error = %error, retired = %self.retired.display(), "Failed to restore the previous CLI executable");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmanaged_binary_is_never_deleted() {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("dessa");
        std::fs::write(&executable, "test").unwrap();
        assert!(CliInstallation::from_executable(&executable).is_err());
        assert!(executable.exists());
    }

    #[test]
    fn receipt_and_binary_must_match() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let executable = bin.join(format!("dessa{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&executable, "test").unwrap();
        let receipt = temp.path().join(".crates2.json");
        let binary_name = format!("dessa{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(
            &receipt,
            serde_json::json!({"installs":{"another 1.0.0 (registry+test)":{"bins":[binary_name]}}}).to_string(),
        )
        .unwrap();
        assert!(CliInstallation::from_executable(&executable).is_err());
        std::fs::write(
            &receipt,
            serde_json::json!({"installs":{"dessa 0.1.0 (registry+test)":{"bins":[binary_name]}}})
                .to_string(),
        )
        .unwrap();
        assert_eq!(
            CliInstallation::from_executable(&executable).unwrap().root,
            temp.path()
        );
    }

    #[test]
    fn image_swap_keeps_a_copy_available_and_restores_on_drop() {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("dessa.exe");
        std::fs::write(&executable, b"working CLI").unwrap();
        let image = RunningImage::prepare(&executable).unwrap();
        let retired = image.retired.clone();
        assert_eq!(std::fs::read(&executable).unwrap(), b"working CLI");
        assert_eq!(std::fs::read(&retired).unwrap(), b"working CLI");
        drop(image);
        assert_eq!(std::fs::read(&executable).unwrap(), b"working CLI");
        assert!(!retired.exists());
    }

    #[test]
    fn image_swap_restores_after_failed_cargo_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("dessa.exe");
        std::fs::write(&executable, b"previous CLI").unwrap();
        let mut image = RunningImage::prepare(&executable).unwrap();
        std::fs::write(&executable, b"incomplete replacement").unwrap();
        image.restore().unwrap();
        assert_eq!(std::fs::read(&executable).unwrap(), b"previous CLI");
        assert!(!image.retired.exists());
    }

    #[test]
    fn image_swap_restores_after_failed_cargo_removal() {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("dessa.exe");
        std::fs::write(&executable, b"previous CLI").unwrap();
        let mut image = RunningImage::prepare(&executable).unwrap();
        std::fs::remove_file(&executable).unwrap();
        image.restore().unwrap();
        assert_eq!(std::fs::read(&executable).unwrap(), b"previous CLI");
        assert!(!image.retired.exists());
    }
}
