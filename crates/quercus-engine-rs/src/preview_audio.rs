//! Owned preview-audio buffers and level analysis.

use std::ffi::c_void;

use crate::audio::LevelStats;
use crate::types::TimeRange;

#[cfg_attr(
	all(windows, feature = "engine-cdylib"),
	windows,
	link(
		name = "quercus_engine.dll.lib",
		kind = "dylib",
		modifiers = "+verbatim"
	)
)]
#[cfg_attr(
	all(not(windows), feature = "engine-cdylib"),
	link(name = "quercus_engine", kind = "dylib")
)]
unsafe extern "C" {
	fn quercus_audio_buffer_add_ref(audio: *const c_void);
	fn quercus_audio_buffer_release(audio: *const c_void);
	fn quercus_audio_buffer_info(audio: *const c_void, out: *mut AudioBlockInfo) -> bool;
	fn quercus_audio_buffer_copy_samples(
		audio: *const c_void,
		dst: *mut f32,
		capacity: usize,
	) -> usize;
}

/// Timing, output layout and interleaved-element count of an audio block.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AudioBlockInfo {
	/// The `range` field.
	pub range: TimeRange,
	/// The `sample_rate` field.
	pub sample_rate: i32,
	/// The `channel_layout` field.
	pub channel_layout: u64,
	/// The `channel_count` field.
	pub channel_count: i32,
	/// Number of F32 values (`frames * channels`), not frame count.
	pub sample_count: usize,
}

/// Reference-counted immutable F32 audio block.
pub struct AudioBlock {
	ptr: *const c_void,
}

// SAFETY: the engine buffer is reference counted and immutable.
unsafe impl Send for AudioBlock {}
// SAFETY: shared accessors only copy samples/metadata.
unsafe impl Sync for AudioBlock {}

impl AudioBlock {
	/// Wraps a raw engine audio-buffer pointer, or `None` when it is null.
	///
	/// Takes ownership of the reference the C call returned: the block releases
	/// it on `Drop` and clones add a reference. Only pointers produced by the
	/// engine's preview-audio path (e.g. from `quercus_task_take_audio`) may be
	/// passed here; constructing a block from any other pointer would release
	/// memory the engine does not own.
	///
	/// # Arguments
	///
	/// * `ptr` - pointer returned by the engine; null means no buffer.
	pub(crate) fn from_raw(ptr: *const c_void) -> Option<Self> {
		(!ptr.is_null()).then_some(Self { ptr })
	}

	/// Returns timing and output-layout metadata.
	pub fn info(&self) -> AudioBlockInfo {
		let mut info = AudioBlockInfo::default();
		unsafe { quercus_audio_buffer_info(self.ptr, &mut info) }
			.then_some(info)
			.unwrap_or_default()
	}

	/// Copies the interleaved F32 samples into an owned vector.
	pub fn samples(&self) -> Vec<f32> {
		let info = self.info();
		let mut samples = vec![0.0; info.sample_count];
		let written = unsafe {
			quercus_audio_buffer_copy_samples(self.ptr, samples.as_mut_ptr(), samples.len())
		};
		if written == samples.len() {
			samples
		} else {
			Vec::new()
		}
	}

	/// Number of sample frames per channel.
	pub fn frame_count(&self) -> usize {
		let info = self.info();
		info.sample_count / info.channel_count.max(1) as usize
	}

	/// Computes per-channel and aggregate levels independently of output-device
	/// playback state. Analysis runs on the caller's owned copy.
	pub fn levels(&self) -> LevelStats {
		let info = self.info();
		let samples = self.samples();
		let channels = info.channel_count.max(1) as usize;
		let mut planar = vec![Vec::new(); channels];
		for (index, sample) in samples.into_iter().enumerate() {
			planar[index % channels].push(sample);
		}
		let lanes: Vec<&[f32]> = planar.iter().map(Vec::as_slice).collect();
		crate::audio::analyze_samples(&lanes)
	}
}

impl Clone for AudioBlock {
	fn clone(&self) -> Self {
		unsafe { quercus_audio_buffer_add_ref(self.ptr) };
		Self { ptr: self.ptr }
	}
}

impl Drop for AudioBlock {
	fn drop(&mut self) {
		unsafe { quercus_audio_buffer_release(self.ptr) };
	}
}

#[cfg(test)]
mod tests {
	use crate::edit;
	use crate::editor::EditorSession;
	use crate::node;
	use crate::preview;
	use crate::test_support;
	use std::fs;
	use std::thread;
	use std::time;

	#[test]
	fn source_program_audio_blocks_levels_and_muted_tracks() {
		let _guard = node::UNDO_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
		let session = EditorSession::new().expect("session");
		let sequence = session.create_sequence("Audio").expect("sequence");
		let media = test_support::make_test_clip_with_audio("preview_audio");
		let footage = session.project().import_footage(&media).expect("footage");
		session
			.execute(edit::EditCommand::PlaceFootageClip {
				footage,
				kind: crate::editor::TrackKind::Audio,
				track_index: 0,
				in_ts: 0,
				out_ts: 25,
				media_in_ts: 0,
			})
			.expect("place audio");

		let source_session =
			EditorSession::from_project(session.project()).expect("source session");
		let program_session =
			EditorSession::from_project(session.project()).expect("program session");
		let source = preview::PreviewSession::source(source_session, footage, (16, 16))
			.expect("source preview");
		let mut program = preview::PreviewSession::program(program_session, sequence, (16, 16))
			.expect("program preview");
		let source_request = source.request_audio(0.25).expect("source audio request");
		assert_eq!(source_request.generation(), source.generation());
		assert!(source_request.wait(), "source audio failed");
		let source_block = source_request.take().expect("source audio").block;
		assert_eq!(source_block.info().sample_rate, 48_000);
		assert_eq!(source_block.info().channel_count, 2);
		assert_eq!(source_block.frame_count(), 12_000);
		assert!(source_block.levels().max_peak_linear > 0.1);

		let program_request = program.request_audio(0.25).expect("program audio request");
		assert!(program_request.wait(), "program audio failed");
		let program_block = program_request.take().expect("program audio").block;
		assert_eq!(source_block.samples(), program_block.samples());
		assert!(program_block.levels().max_peak_linear > 0.1);
		if program.start_audio_output().is_ok() {
			program
				.push_audio_output(&program_block)
				.expect("push audio");
			program.play().expect("play with audio clock");
			thread::sleep(time::Duration::from_millis(20));
			program.tick(0.02).expect("audio clock tick");
			let _ = preview::PreviewSession::audio_output_seconds();
			let _ = preview::PreviewSession::audio_output_levels();
			program.pause().expect("pause output");
			program.stop_audio_output().expect("stop output");
		} else {
			println!("SKIP: no audio output device in this environment");
		}

		let snapshot = session.snapshot();
		let track = snapshot
			.sequences
			.iter()
			.find(|item| item.id == sequence)
			.and_then(|item| {
				item.tracks
					.iter()
					.find(|track| track.kind == Some(crate::editor::TrackKind::Audio))
			})
			.expect("audio track")
			.id;
		session
			.execute(edit::EditCommand::SetTrackMuted { track, muted: true })
			.expect("mute");
		let muted_session = EditorSession::from_project(session.project()).expect("muted session");
		let muted = preview::PreviewSession::program(muted_session, sequence, (16, 16))
			.expect("muted preview");
		let request = muted.request_audio(0.25).expect("muted request");
		assert!(request.wait());
		let block = request.take().expect("muted block").block;
		assert!(block.samples().iter().all(|sample| *sample == 0.0));
		assert!(block.levels().silence);
		let _ = fs::remove_file(media);
	}

	#[test]
	fn track_solo_and_mute_precedence_preview_and_export_parity() {
		let _guard = node::UNDO_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
		if !crate::render::manager_init(crate::render::RenderBackend::Threads) {
			assert!(crate::render::manager_is_initialized());
		}

		let session = EditorSession::new().expect("session");
		let sequence = session.create_sequence("Solo Parity").expect("sequence");
		let audio_count = session
			.snapshot()
			.sequences
			.into_iter()
			.find(|s| s.id == sequence)
			.expect("sequence snapshot")
			.tracks
			.into_iter()
			.filter(|t| t.kind == Some(crate::editor::TrackKind::Audio))
			.count();
		if audio_count < 2 {
			session
				.execute(edit::EditCommand::AddTrack {
					kind: crate::editor::TrackKind::Audio,
				})
				.expect("second audio track");
		}

		let media = test_support::make_test_clip_with_audio("solo_parity");
		let footage = session.project().import_footage(&media).expect("footage");
		// Place non-overlapping clips on track 0 [0, 12) (0.00..0.48s) and
		// track 1 [13, 25) (0.52..1.00s) so each half identifies its track.
		session
			.execute(edit::EditCommand::PlaceFootageClip {
				footage,
				kind: crate::editor::TrackKind::Audio,
				track_index: 0,
				in_ts: 0,
				out_ts: 12,
				media_in_ts: 0,
			})
			.expect("place track 0");
		session
			.execute(edit::EditCommand::PlaceFootageClip {
				footage,
				kind: crate::editor::TrackKind::Audio,
				track_index: 1,
				in_ts: 13,
				out_ts: 25,
				media_in_ts: 0,
			})
			.expect("place track 1");

		let audio_tracks: Vec<_> = session
			.snapshot()
			.sequences
			.into_iter()
			.find(|s| s.id == sequence)
			.expect("sequence snapshot")
			.tracks
			.into_iter()
			.filter(|t| t.kind == Some(crate::editor::TrackKind::Audio))
			.map(|t| t.id)
			.collect();
		assert!(audio_tracks.len() >= 2);
		let track0 = audio_tracks[0];

		let render_window = |start_num: i64, end_num: i64| -> super::AudioBlock {
			let range = crate::types::TimeRange::new(
				crate::types::Rational::new(start_num, 100),
				crate::types::Rational::new(end_num, 100),
			);
			let task = crate::task::render_audio(&session.project(), sequence, range, 48_000, 0x3)
				.expect("render_audio task");
			assert!(task.wait(), "render_audio failed: {}", task.error());
			task.take_audio().expect("audio buffer")
		};
		let export_window_is_audible = |tag: &str| -> (bool, bool) {
			let wav_path = std::env::temp_dir()
				.join(format!(
					"quercus_solo_parity_{}_{tag}.wav",
					std::process::id()
				))
				.to_string_lossy()
				.into_owned();
			let params = crate::task::EncodingParams {
				format: crate::codec::Format::WAV as i32,
				video_enabled: false,
				audio_enabled: true,
				audio_codec: crate::codec::Codec::PCM as i32,
				audio_sample_rate: 48_000,
				audio_channel_layout: 0x3,
				export_length_num: 1,
				export_length_den: 1,
				..crate::task::EncodingParams::default()
			};
			let task = crate::task::export(&session.project(), sequence, &wav_path, &params)
				.expect("export task");
			assert!(task.wait(), "export failed: {}", task.error());
			let exported = session
				.project()
				.import_footage(&wav_path)
				.expect("import exported wav");
			let check_half = |start_num: i64, end_num: i64| -> bool {
				let r = crate::types::TimeRange::new(
					crate::types::Rational::new(start_num, 100),
					crate::types::Rational::new(end_num, 100),
				);
				let t = crate::task::render_audio(&session.project(), exported, r, 48_000, 0x3)
					.expect("read exported wav");
				assert!(t.wait());
				!t.take_audio().expect("exported buffer").levels().silence
			};
			let halves = (check_half(0, 40), check_half(55, 95));
			let _ = fs::remove_file(&wav_path);
			halves
		};

		// 1. Baseline (no solo): both preview and export hear track 0 and track 1.
		assert!(!render_window(0, 40).levels().silence);
		assert!(!render_window(55, 95).levels().silence);
		assert_eq!(export_window_is_audible("base"), (true, true));

		// 2. Solo track 0: preview and export both keep track 0 and silence track 1.
		session
			.execute(edit::EditCommand::SetTrackSolo {
				track: track0,
				solo: true,
			})
			.expect("solo track0");
		let prog_session = EditorSession::from_project(session.project()).expect("program session");
		let mut program = preview::PreviewSession::program(prog_session, sequence, (16, 16))
			.expect("program preview");
		let first_req = program.request_audio(0.25).expect("preview first half");
		assert!(first_req.wait());
		assert!(!first_req.take().expect("first").block.levels().silence);
		program
			.seek(crate::types::Rational::new(55, 100))
			.expect("seek second half");
		let second_req = program.request_audio(0.25).expect("preview second half");
		assert!(second_req.wait());
		assert!(second_req.take().expect("second").block.levels().silence);
		assert!(!render_window(0, 40).levels().silence);
		assert!(render_window(55, 95).levels().silence);
		assert_eq!(export_window_is_audible("solo0"), (true, false));

		// 3. Mute + Solo track 0: mute overrides solo and track 1 stays silent.
		session
			.execute(edit::EditCommand::SetTrackMuted {
				track: track0,
				muted: true,
			})
			.expect("mute soloed track0");
		assert!(render_window(0, 40).levels().silence);
		assert!(render_window(55, 95).levels().silence);
		assert_eq!(export_window_is_audible("solo_mute0"), (false, false));

		// 4. Unsolo + unmute restores both tracks.
		session
			.execute(edit::EditCommand::SetTrackSolo {
				track: track0,
				solo: false,
			})
			.expect("unsolo track0");
		session
			.execute(edit::EditCommand::SetTrackMuted {
				track: track0,
				muted: false,
			})
			.expect("unmute track0");
		assert!(!render_window(0, 40).levels().silence);
		assert!(!render_window(55, 95).levels().silence);
		assert_eq!(export_window_is_audible("restored"), (true, true));

		let _ = fs::remove_file(media);
	}

	#[test]
	fn disabled_clip_preview_and_export_are_silent_and_undo_restores_audio() {
		let _guard = node::UNDO_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
		if !crate::render::manager_init(crate::render::RenderBackend::Threads) {
			assert!(crate::render::manager_is_initialized());
		}

		let session = EditorSession::new().expect("session");
		let sequence = session.create_sequence("Disabled Clip Audio").expect("sequence");
		let media = test_support::make_test_clip_with_audio("disabled_clip_audio");
		let footage = session.project().import_footage(&media).expect("footage");
		session
			.execute(edit::EditCommand::PlaceFootageClip {
				footage,
				kind: crate::editor::TrackKind::Audio,
				track_index: 0,
				in_ts: 0,
				out_ts: 25,
				media_in_ts: 0,
			})
			.expect("place audio");
		let clip = session
			.snapshot()
			.sequences
			.into_iter()
			.find(|item| item.id == sequence)
			.and_then(|item| {
				item.tracks
					.into_iter()
					.find(|track| track.kind == Some(crate::editor::TrackKind::Audio))
			})
			.and_then(|track| track.clips.first().map(|clip| clip.id))
			.expect("audio clip");

		let preview_is_silent = || {
			let preview_session =
				EditorSession::from_project(session.project()).expect("preview session");
			let program = preview::PreviewSession::program(preview_session, sequence, (16, 16))
				.expect("program preview");
			let request = program.request_audio(0.25).expect("preview audio request");
			assert!(request.wait(), "preview audio failed");
			request.take().expect("preview audio").block.levels().silence
		};
		let export_is_silent = |tag: &str| {
			let wav_path = std::env::temp_dir()
				.join(format!(
					"quercus_disabled_clip_audio_{}_{tag}.wav",
					std::process::id()
				))
				.to_string_lossy()
				.into_owned();
			let params = crate::task::EncodingParams {
				format: crate::codec::Format::WAV as i32,
				video_enabled: false,
				audio_enabled: true,
				audio_codec: crate::codec::Codec::PCM as i32,
				audio_sample_rate: 48_000,
				audio_channel_layout: 0x3,
				export_length_num: 1,
				export_length_den: 1,
				..crate::task::EncodingParams::default()
			};
			let task = crate::task::export(&session.project(), sequence, &wav_path, &params)
				.expect("export task");
			assert!(task.wait(), "export failed: {}", task.error());
			let exported = session
				.project()
				.import_footage(&wav_path)
				.expect("import exported wav");
			let range = crate::types::TimeRange::new(
				crate::types::Rational::new(0, 1),
				crate::types::Rational::new(1, 1),
			);
			let task = crate::task::render_audio(&session.project(), exported, range, 48_000, 0x3)
				.expect("read exported wav");
			assert!(task.wait(), "exported audio read failed: {}", task.error());
			let silent = task.take_audio().expect("exported audio").levels().silence;
			let _ = fs::remove_file(wav_path);
			silent
		};

		assert!(!preview_is_silent(), "enabled clip must be audible");
		assert!(!export_is_silent("enabled"), "enabled clip must export audio");

		session
			.execute(edit::EditCommand::SetBlocksEnabled {
				clips: vec![clip],
				enabled: false,
			})
			.expect("disable clip");
		assert!(preview_is_silent(), "disabled clip preview must be silent");

		assert!(node::undo(), "undo clip disable");
		assert!(!preview_is_silent(), "undo must restore preview audio");
		assert!(node::redo(), "redo clip disable");
		assert!(preview_is_silent(), "redo must silence preview audio");
		assert!(export_is_silent("disabled"), "disabled clip export must be silent");
		let _ = fs::remove_file(media);
	}
}
