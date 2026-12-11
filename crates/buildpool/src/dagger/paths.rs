use crate::Job;
use anyhow::{Context, Result, ensure};
use std::path::{Component, Path, PathBuf};

const PRIVATE_FILES: &[&str] = &["**/.git", "**/.env", "**/.env.*", "**/.aws", "**/.ssh"];

pub(super) fn private_files(root: &Path, internal_paths: &[PathBuf]) -> Result<Vec<String>> {
    let mut excludes: Vec<String> = PRIVATE_FILES
        .iter()
        .map(|item| (*item).to_owned())
        .collect();
    for file in internal_paths {
        if let Ok(relative) = file.strip_prefix(root) {
            let relative = relative
                .to_str()
                .context("controller state path inside the source must be UTF-8")?;
            let mut literal = String::new();
            if relative.starts_with('!') {
                literal.push('\\');
            }
            for character in relative.chars() {
                if matches!(character, '*' | '?' | '[' | ']' | '\\') {
                    literal.push('\\');
                }
                literal.push(character);
            }
            excludes.push(literal);
        }
    }
    Ok(excludes)
}

pub(crate) fn validate_paths(job: &Job) -> Result<()> {
    for path in job.caches.values() {
        ensure!(
            path.is_absolute()
                && path.components().count() > 1
                && !path
                    .components()
                    .any(|component| component == Component::ParentDir)
                && path != Path::new("/workspace"),
            "invalid cache mount: {}",
            path.display(),
        );
        ensure!(
            job.caches
                .values()
                .filter(|other| other.starts_with(path))
                .count()
                == 1,
            "overlapping cache mount: {}",
            path.display()
        );
    }
    if let Some(output) = &job.output {
        validate_output_path(job, &output.path)?;
        match output.destination.symlink_metadata() {
            Ok(_) => anyhow::bail!(
                "output destination already exists: {}",
                output.destination.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("checking output destination"),
        }
    }
    Ok(())
}

pub(crate) fn validate_output_path(job: &Job, path: &Path) -> Result<()> {
    ensure!(
        !path.as_os_str().is_empty()
            && path
                .components()
                .all(|item| matches!(item, Component::Normal(_))),
        "output must be a path relative to the source directory",
    );
    let source = Path::new("/workspace").join(path);
    ensure!(
        job.caches.values().all(|cache| !source.starts_with(cache)),
        "output cannot be inside a mutable cache mount"
    );
    Ok(())
}
