//! Atomic, undoable changes to the active sequence's primary video format.

use super::{
	prelude::*,
	project::{lock, node_label, sequence_behavior},
};

/// Apply the display name and primary video settings in a single history row.
/// Capture under the history lock so an intervening edit cannot stale the snapshot.
pub fn set_sequence_parameters(
	project: &ProjectRef,
	seq: NodeId,
	name: &str,
	width: i32,
	height: i32,
	rate: Rational,
	interlaced: bool,
) -> Result<(), String> {
	use quercus_undo::error::Error;

	if width <= 0 || height <= 0 || rate.numerator() <= 0 || rate.denominator() <= 0 {
		return Err("invalid sequence dimensions or frame rate".into());
	}
	quercus_undo::global::push_prepared("Sequence Properties", || {
		let (old_name, old_video) = {
			let guard = lock(project);
			let sequence = sequence_behavior(&guard.graph, seq)
				.ok_or_else(|| Error::Failed("not a live sequence".into()))?;
			(
				node_label(&guard.graph, seq),
				sequence.video_params.first().copied(),
			)
		};
		let video = VideoParams {
			width,
			height,
			frame_rate: rate,
			interlaced,
			..old_video.unwrap_or(VideoParams {
				pixel_format: 4,
				channels: 4,
				..Default::default()
			})
		};
		if name == old_name && Some(video) == old_video {
			return Ok(None);
		}
		let rename = name != old_name;
		let change_width = old_video.is_none_or(|old| old.width != width);
		let change_height = old_video.is_none_or(|old| old.height != height);
		let retime = old_video.is_none_or(|old| old.frame_rate != rate);
		let scan = old_video.is_none_or(|old| old.interlaced != interlaced);
		let apply = |label: String, video: Option<VideoParams>| {
			let project = project.clone();
			move || {
				let mut guard = lock(&project);
				let Some(entry) = guard.graph.get_mut(seq) else {
					return;
				};
				let Some(sequence) = entry
					.behavior
					.as_any_mut()
					.and_then(|a| a.downcast_mut::<SequenceBehavior>())
				else {
					return;
				};
				if rename {
					entry.core.label.clone_from(&label);
				}
				match (sequence.video_params.first_mut(), video) {
					(Some(first), Some(value)) => {
						// Preserve pixel aspect, origin and storage format updated
						// independently through the lower-level sequence APIs.
						if change_width {
							first.width = value.width;
						}
						if change_height {
							first.height = value.height;
						}
						if retime {
							first.frame_rate = value.frame_rate;
						}
						if scan {
							first.interlaced = value.interlaced;
						}
					}
					(None, Some(value)) => sequence.video_params.push(value),
					(Some(_), None) => {
						sequence.video_params.remove(0);
					}
					(None, None) => {}
				}
			}
		};
		Ok(Some(quercus_undo::undocommand::UndoCommand::from_closures(
			apply(name.to_owned(), Some(video)),
			apply(old_name, old_video),
		)))
	})
	.map_err(|e| e.to_string())
}
