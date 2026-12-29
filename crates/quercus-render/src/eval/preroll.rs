//! At most one upcoming decoder outside the active LRU. Never seek a decoder
//! already in use, and never send a project or a GPU image across this boundary.
use super::*;
use quercus_codec::decoder::Decoder;
use quercus_node::{
	block::{ClipBlockBehavior, transition_input},
	footage::FootageBehavior,
	graph::Graph,
	id::NodeId,
};

struct Pending {
	key: (String, i32),
	task: std::thread::JoinHandle<Option<Arc<FFmpegDecoder>>>,
}
static NEXT: Mutex<Option<Pending>> = Mutex::new(None);

pub(crate) fn drain() {
	let pending = NEXT.lock().unwrap_or_else(|e| e.into_inner()).take();
	if let Some(job) = pending {
		let _ = job.task.join();
	}
}

pub(super) fn take(key: &(String, i32)) -> Option<Arc<FFmpegDecoder>> {
	let mut slot = NEXT.lock().unwrap_or_else(|e| e.into_inner());
	if &slot.as_ref()?.key != key {
		return None;
	}
	let job = slot.take()?;
	drop(slot);
	job.task.join().ok()?
}

pub(super) fn prepare(
	graph: &Graph,
	transition: NodeId,
	start: Rational,
	preview: bool,
) -> Option<()> {
	let clip = graph.connected_output(transition, transition_input::IN_BLOCK, -1)?;
	let block = graph
		.get(clip)?
		.behavior
		.as_any()?
		.downcast_ref::<ClipBlockBehavior>()?;
	if !block.core.enabled {
		return None;
	}
	let time = block.core.media_time(start);
	let mut id = clip;
	for _ in 0..32 {
		id = graph.connected_output(id, "tex_in", -1)?;
		let Some(source) = graph
			.get(id)?
			.behavior
			.as_any()
			.and_then(|a| a.downcast_ref::<FootageBehavior>())
		else {
			continue;
		};
		let key = source.video_media(preview)?;
		let path = std::path::Path::new(&key.0);
		if !matches!(
			path.extension()?.to_str()?.to_ascii_lowercase().as_str(),
			"mov" | "mp4" | "m4v"
		) || decoders().contains_key(&key)
			|| !path.is_file()
		{
			return None;
		}
		let mut slot = NEXT.lock().unwrap_or_else(|e| e.into_inner());
		if slot
			.as_ref()
			.is_some_and(|job| job.key == key || !job.task.is_finished())
		{
			return None;
		}
		let stream = CodecStream::with_block(key.0.clone(), key.1, None);
		let task = std::thread::Builder::new()
			.name("cut-preroll".into())
			.spawn(move || {
				let decoder = Arc::new(FFmpegDecoder::new());
				decoder.open(&stream).ok()?;
				decoder.prime_video(time).ok()?;
				Some(decoder)
			})
			.ok()?;
		*slot = Some(Pending { key, task });
		return Some(());
	}
	None
}
