//! Loading job files: YAML files, directories of them, or stdin.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::plan::{self, ValidationError};
use crate::spec::{self, SpecError, VideoSpec};

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("cannot read {path}")]
    Read { path: PathBuf, source: std::io::Error },
    #[error("{path}")]
    Spec { path: PathBuf, source: SpecError },
    #[error("{name}")]
    Invalid { name: String, source: ValidationError },
}

/// A video to render with a unique display/file name.
#[derive(Debug)]
pub struct Job {
    pub name: String,
    pub spec: VideoSpec,
}

/// Reads and validates all inputs (files, directories of `*.yaml`/`*.yml`, `-` for stdin) before
/// anything is rendered.
pub fn load(inputs: &[PathBuf], cfg: &Config) -> Result<Vec<Job>, LoadError> {
    let mut jobs = Vec::new();
    let mut used = HashSet::new();
    for (path, text) in read_sources(inputs)? {
        let videos = spec::parse(&text).map_err(|source| LoadError::Spec { path: path.clone(), source })?;
        let stem = path.file_stem().map_or_else(|| "video".to_owned(), |s| s.to_string_lossy().into_owned());
        let many = videos.len() > 1;
        for (i, spec) in videos.into_iter().enumerate() {
            let base = spec.name.clone().unwrap_or_else(|| if many { format!("{stem}-{}", i + 1) } else { stem.clone() });
            let mut name = base.clone();
            let mut n = 2;
            while !used.insert(name.clone()) {
                name = format!("{base}-{n}");
                n += 1;
            }
            plan::validate(&spec, cfg.max_width, cfg.max_height).map_err(|source| LoadError::Invalid { name: name.clone(), source })?;
            jobs.push(Job { name, spec });
        }
    }
    Ok(jobs)
}

fn read_sources(inputs: &[PathBuf]) -> Result<Vec<(PathBuf, String)>, LoadError> {
    let read = |path: &Path| std::fs::read_to_string(path).map_err(|source| LoadError::Read { path: path.to_owned(), source });
    let mut sources = Vec::new();
    for input in inputs {
        if input == Path::new("-") {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text).map_err(|source| LoadError::Read { path: input.clone(), source })?;
            sources.push((PathBuf::from("stdin"), text));
        } else if input.is_dir() {
            let entries = std::fs::read_dir(input).map_err(|source| LoadError::Read { path: input.clone(), source })?;
            let mut files: Vec<PathBuf> =
                entries.filter_map(Result::ok).map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "yaml" || e == "yml")).collect();
            files.sort();
            for file in files {
                let text = read(&file)?;
                sources.push((file, text));
            }
        } else {
            sources.push((input.clone(), read(input)?));
        }
    }
    Ok(sources)
}
