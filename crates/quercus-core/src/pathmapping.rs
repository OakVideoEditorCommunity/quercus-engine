// Quercus Video Editor - Non-Linear Video Editor
// Copyright (C) 2026 Quercus Team
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

//! Process-local mappings for media and other external file paths.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static MAPPINGS: OnceLock<Mutex<Vec<(PathBuf, PathBuf)>>> = OnceLock::new();

fn slot() -> &'static Mutex<Vec<(PathBuf, PathBuf)>> {
	MAPPINGS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Replace all process-local mappings, preserving longest-prefix-first lookup.
pub fn set_path_mappings(mut mappings: Vec<(PathBuf, PathBuf)>) {
	mappings.retain(|(source, target)| {
		!source.as_os_str().is_empty() && source.is_absolute() && target.is_absolute()
	});
	mappings.sort_by_key(|(source, _)| std::cmp::Reverse(source.components().count()));
	*slot().lock().unwrap_or_else(|e| e.into_inner()) = mappings;
}

/// Clear every mapping.
pub fn clear_path_mappings() {
	slot().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

fn same_component(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
	if cfg!(windows) || cfg!(target_os = "macos") {
		left.to_string_lossy()
			.eq_ignore_ascii_case(&right.to_string_lossy())
	} else {
		left == right
	}
}

/// Replace `source` with `target` only at a complete path-component boundary.
pub fn remap_prefix(path: &Path, source: &Path, target: &Path) -> Option<PathBuf> {
	let actual: Vec<_> = path.components().collect();
	let prefix: Vec<_> = source.components().collect();
	if prefix.is_empty() || actual.len() < prefix.len() {
		return None;
	}
	if !prefix
		.iter()
		.zip(&actual)
		.all(|(a, b)| same_component(a.as_os_str(), b.as_os_str()))
	{
		return None;
	}
	let mut result = target.to_path_buf();
	for component in &actual[prefix.len()..] {
		result.push(component);
	}
	Some(result)
}

/// Resolve one path using the longest matching source prefix.
pub fn resolve_path(path: &Path) -> PathBuf {
	let mappings = slot().lock().unwrap_or_else(|e| e.into_inner());
	for (source, target) in mappings.iter() {
		if let Some(mapped) = remap_prefix(path, source, target) {
			return mapped;
		}
	}
	path.to_path_buf()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn maps_whole_components_using_longest_prefix() {
		set_path_mappings(vec![
			(PathBuf::from("/media"), PathBuf::from("/local")),
			(PathBuf::from("/media/team"), PathBuf::from("/other")),
		]);
		assert_eq!(
			resolve_path(Path::new("/media/team/a.mov"),),
			PathBuf::from("/other/a.mov")
		);
		assert_eq!(
			resolve_path(Path::new("/media/b.mov")),
			PathBuf::from("/local/b.mov")
		);
		assert_eq!(
			resolve_path(Path::new("/media/teamwork/a.mov")),
			PathBuf::from("/local/teamwork/a.mov")
		);
		clear_path_mappings();
	}
}
