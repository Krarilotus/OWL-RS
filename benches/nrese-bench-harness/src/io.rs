use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Serialize;

pub fn write_json_report<T: Serialize>(path: PathBuf, value: &T) -> Result<()> {
    let json = serde_json::to_string_pretty(value).context("failed to serialize report json")?;
    fs::write(&path, json).with_context(|| format!("failed to write {:?}", path))
}
