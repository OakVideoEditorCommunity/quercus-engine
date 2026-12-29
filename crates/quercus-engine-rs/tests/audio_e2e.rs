#![cfg(any(feature = "engine-rlib", feature = "engine-cdylib"))]

use quercus_engine_rs::audio::{
	CHANNEL_LAYOUT_5POINT1, CHANNEL_LAYOUT_5POINT1_BACK, CHANNEL_LAYOUT_STEREO, SampleFormat,
};
use quercus_engine_rs::codec::{Codec, EncoderSession, EncodingParams as CodecParams, Format};
use quercus_engine_rs::edit::EditCommand;
use quercus_engine_rs::editor::{EditorSession, KeyframeInterpolation, TrackKind};
use quercus_engine_rs::node::{NodeId, NodeKind, Project};
use quercus_engine_rs::preview::PreviewSession;
use quercus_engine_rs::preview_audio::AudioBlock;
use quercus_engine_rs::render::{RenderBackend, manager_init, manager_is_initialized};
use quercus_engine_rs::task::{EncodingParams, TaskState, export, render_audio};
use quercus_engine_rs::types::{Rational, TimeRange};
use std::env;
use std::f32::consts::TAU;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Mutex;

const AUDIO_VOLUME_ID: &str = "org.olivevideoeditor.Olive.volume";
const AUDIO_PAN_ID: &str = "org.olivevideoeditor.Olive.pan";
const AUDIO_EQ_ID: &str = "org.olivevideoeditor.Olive.eq";
const AUDIO_COMPRESSOR_ID: &str = "org.olivevideoeditor.Olive.compressor";
const AUDIO_LIMITER_ID: &str = "org.olivevideoeditor.Olive.limiter";
const AUDIO_GATE_ID: &str = "org.olivevideoeditor.Olive.gate";
const AUDIO_DUCKING_ID: &str = "org.olivevideoeditor.Olive.ducking";

static SERIAL: Mutex<()> = Mutex::new(());

struct TempFile(PathBuf);

impl Drop for TempFile {
	fn drop(&mut self) {
		let _ = fs::remove_file(&self.0);
	}
}

fn temp_path(tag: &str, ext: &str) -> TempFile {
	TempFile(env::temp_dir().join(format!(
		"quercussdk_audio_e2e_{tag}_{}.{ext}",
		process::id()
	)))
}

fn init_render() {
	if !manager_init(RenderBackend::Threads) {
		assert!(manager_is_initialized());
	}
}

fn one_sec() -> TimeRange {
	TimeRange::new(Rational::new(0, 1), Rational::new(1, 1))
}

fn write_wav_fixture_with(
	tag: &str,
	sample_rate: i32,
	channel_layout: u64,
	mut sample_at: impl FnMut(usize) -> f32,
) -> TempFile {
	let file = temp_path(tag, "wav");
	let channels = channel_layout.count_ones().max(1) as usize;
	let mut params = CodecParams::new();
	params
		.set_filename(file.0.to_str().expect("utf-8 temp path"))
		.expect("set wav filename");
	params.format = Format::WAV as i32;
	params.audio_enabled = 1;
	params.audio_codec = Codec::PCM as i32;
	params.audio_sample_rate = sample_rate;
	params.audio_channel_layout = channel_layout;
	params.audio_sample_format = SampleFormat::F32 as i32;

	let session = EncoderSession::create(&params).expect("create wav encoder");
	session.open().expect("open wav encoder");
	let mut samples = Vec::with_capacity(sample_rate as usize * channels);
	for frame in 0..sample_rate as usize {
		let v = sample_at(frame);
		for _ in 0..channels {
			samples.push(v);
		}
	}
	session
		.write_audio(&samples, sample_rate)
		.expect("write wav samples");
	session.flush().expect("flush wav encoder");
	session.close().expect("close wav encoder");
	file
}

fn write_wav_fixture(
	tag: &str,
	sample_rate: i32,
	channel_layout: u64,
	freq_hz: f32,
	amp: f32,
) -> TempFile {
	write_wav_fixture_with(tag, sample_rate, channel_layout, |frame| {
		(frame as f32 * freq_hz * TAU / sample_rate as f32).sin() * amp
	})
}

fn write_constant_wav_fixture(
	tag: &str,
	sample_rate: i32,
	channel_layout: u64,
	amp: f32,
) -> TempFile {
	write_wav_fixture_with(tag, sample_rate, channel_layout, |_| amp)
}

fn setup_audio_sequence(name: &str, media_path: &Path) -> (EditorSession, NodeId, NodeId) {
	let session = EditorSession::new().expect("editor session");
	let sequence = session.create_sequence(name).expect("create sequence");
	let fps = session
		.snapshot()
		.sequences
		.into_iter()
		.find(|s| s.id == sequence)
		.map(|s| s.frame_rate)
		.unwrap_or(Rational::new(25, 1));
	let one_sec_ticks = (fps.num as f64 / fps.den.max(1) as f64).round().max(1.0) as i64;
	let footage = session
		.project()
		.import_footage(media_path.to_str().expect("utf-8 media path"))
		.expect("import audio footage");
	let clip = session
		.execute(EditCommand::PlaceFootageClip {
			footage,
			kind: TrackKind::Audio,
			track_index: 0,
			in_ts: 0,
			out_ts: one_sec_ticks,
			media_in_ts: 0,
		})
		.expect("place audio clip")
		.primary
		.expect("placed clip id");
	(session, sequence, clip)
}

fn export_audio_only(
	project: &Project,
	sequence: NodeId,
	out_path: &Path,
	format: Format,
	codec: Codec,
	sample_rate: i32,
	channel_layout: u64,
	audio_bit_rate: i64,
) {
	let params = EncodingParams {
		format: format as i32,
		video_enabled: false,
		audio_enabled: true,
		audio_codec: codec as i32,
		audio_sample_rate: sample_rate,
		audio_channel_layout: channel_layout,
		audio_bit_rate,
		export_length_num: 1,
		export_length_den: 1,
		..EncodingParams::default()
	};
	let task = export(
		project,
		sequence,
		out_path.to_str().expect("utf-8 export path"),
		&params,
	)
	.expect("start audio export task");
	assert!(task.wait(), "audio export failed: {}", task.error());
	assert_eq!(task.state(), TaskState::Succeeded);
	let size = fs::metadata(out_path).expect("export file metadata").len();
	assert!(size > 0, "exported audio file must not be empty");
}

fn render_sequence_range(
	project: &Project,
	sequence: NodeId,
	range: TimeRange,
	rate: i32,
	layout: u64,
) -> AudioBlock {
	let task = render_audio(project, sequence, range, rate, layout).expect("render_audio");
	assert!(task.wait(), "render_audio failed: {}", task.error());
	task.take_audio().expect("take rendered audio")
}

fn render_sequence_block(
	project: &Project,
	sequence: NodeId,
	rate: i32,
	layout: u64,
) -> AudioBlock {
	render_sequence_range(project, sequence, one_sec(), rate, layout)
}

fn render_sequence_chunked(
	project: &Project,
	sequence: NodeId,
	boundaries: &[Rational],
	rate: i32,
	layout: u64,
) -> (Vec<f32>, Vec<usize>) {
	let channels = layout.count_ones().max(1) as usize;
	let mut stitched = Vec::new();
	let mut split_frames = Vec::new();
	for window in boundaries.windows(2) {
		let block = render_sequence_range(
			project,
			sequence,
			TimeRange::new(window[0], window[1]),
			rate,
			layout,
		);
		assert_eq!(block.info().sample_rate, rate);
		assert_eq!(block.info().channel_count, channels as i32);
		stitched.extend_from_slice(&block.samples());
		split_frames.push(stitched.len() / channels);
	}
	split_frames.pop();
	(stitched, split_frames)
}

fn render_preview_one_sec(session: &EditorSession, sequence: NodeId) -> Vec<f32> {
	let preview_session = EditorSession::from_project(session.project()).expect("preview session");
	let mut program =
		PreviewSession::program(preview_session, sequence, (16, 16)).expect("program preview");
	program
		.seek(Rational::new(0, 1))
		.expect("seek preview to 0");
	let preview_req = program.request_audio(1.0).expect("request preview audio");
	assert!(preview_req.wait(), "preview audio wait");
	preview_req.take().expect("take preview").block.samples()
}

fn save_and_reopen_sequence_and_clip(
	session: EditorSession,
	tag: &str,
	sequence_name: &str,
) -> (TempFile, EditorSession, NodeId, NodeId) {
	let ove = temp_path(tag, "ove");
	let ove_str = ove.0.to_str().expect("utf-8 ove path");
	session.save(ove_str).expect("save .ove project");
	session.close();
	drop(session);

	let reopened = EditorSession::open(ove_str).expect("reopen .ove project");
	let snapshot = reopened.snapshot();
	let seq_snapshot = snapshot
		.sequences
		.iter()
		.find(|s| s.name == sequence_name)
		.expect("reloaded sequence in snapshot");
	let sequence = seq_snapshot.id;
	let clip = seq_snapshot
		.tracks
		.iter()
		.filter(|t| t.kind == Some(TrackKind::Audio))
		.flat_map(|t| t.clips.iter())
		.find(|c| c.kind == Some(NodeKind::Clip))
		.expect("reloaded audio clip in snapshot")
		.id;
	assert!(sequence.is_valid());
	assert!(clip.is_valid());
	assert!(reopened.set_current_sequence(sequence));
	(ove, reopened, sequence, clip)
}

fn assert_all_finite(samples: &[f32], label: &str) {
	assert!(
		samples.iter().all(|s| s.is_finite()),
		"{label}: sample buffer contains NaN or Inf"
	);
}

fn max_abs_diff(a: &[f32], b: &[f32]) -> f32 {
	assert_eq!(a.len(), b.len());
	assert_all_finite(a, "max_abs_diff(lhs)");
	assert_all_finite(b, "max_abs_diff(rhs)");
	a.iter()
		.zip(b)
		.map(|(x, y)| (x - y).abs())
		.fold(0.0f32, f32::max)
}

fn decode_audio_file(path: &Path, rate: i32, layout: u64) -> AudioBlock {
	let project = Project::new();
	let footage = project
		.import_footage(path.to_str().expect("utf-8 decode path"))
		.expect("import exported audio file");
	let task =
		render_audio(&project, footage, one_sec(), rate, layout).expect("decode render_audio");
	assert!(task.wait(), "decode failed: {}", task.error());
	task.take_audio().expect("take decoded audio")
}

fn export_and_decode_wav(
	project: &Project,
	sequence: NodeId,
	tag: &str,
	rate: i32,
	layout: u64,
) -> AudioBlock {
	let wav = temp_path(tag, "wav");
	export_audio_only(
		project,
		sequence,
		&wav.0,
		Format::WAV,
		Codec::PCM,
		rate,
		layout,
		0,
	);
	decode_audio_file(&wav.0, rate, layout)
}

fn frame_range(rate: i32, start_s: f64, end_s: f64) -> (usize, usize) {
	(
		(start_s * rate as f64).round() as usize,
		(end_s * rate as f64).round() as usize,
	)
}

fn channel_rms(
	samples: &[f32],
	channels: usize,
	ch: usize,
	start_frame: usize,
	end_frame: usize,
) -> f32 {
	let total_frames = samples.len() / channels.max(1);
	let start = start_frame.min(total_frames);
	let end = end_frame.min(total_frames);
	let count = end.saturating_sub(start).max(1) as f64;
	let sum_sq: f64 = (start..end)
		.map(|f| {
			let s = samples[f * channels + ch];
			assert!(s.is_finite(), "channel_rms: non-finite sample at frame {f}");
			let s = s as f64;
			s * s
		})
		.sum();
	(sum_sq / count).sqrt() as f32
}

fn channel_peak(
	samples: &[f32],
	channels: usize,
	ch: usize,
	start_frame: usize,
	end_frame: usize,
) -> f32 {
	let total_frames = samples.len() / channels.max(1);
	let start = start_frame.min(total_frames);
	let end = end_frame.min(total_frames);
	(start..end).fold(0.0f32, |acc, f| {
		let s = samples[f * channels + ch];
		assert!(
			s.is_finite(),
			"channel_peak: non-finite sample at frame {f}"
		);
		acc.max(s.abs())
	})
}

fn max_step_delta(
	samples: &[f32],
	channels: usize,
	ch: usize,
	start_frame: usize,
	end_frame: usize,
) -> f32 {
	let total_frames = samples.len() / channels.max(1);
	let start = start_frame.min(total_frames);
	let end = end_frame.min(total_frames);
	if end <= start + 1 {
		return 0.0;
	}
	let mut max_delta = 0.0f32;
	let mut prev = samples[start * channels + ch];
	assert!(
		prev.is_finite(),
		"max_step_delta: non-finite sample at frame {start}"
	);
	for f in (start + 1)..end {
		let cur = samples[f * channels + ch];
		assert!(
			cur.is_finite(),
			"max_step_delta: non-finite sample at frame {f}"
		);
		max_delta = max_delta.max((cur - prev).abs());
		prev = cur;
	}
	max_delta
}

fn db_diff(a: f32, b: f32) -> f32 {
	20.0 * (a / b).log10()
}

#[test]
fn volume_half_reduces_exported_peak_and_rms_by_6db() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	let src = write_wav_fixture("vol_src", 48_000, 0x3, 440.0, 0.5);
	let (session, sequence, clip) = setup_audio_sequence("Volume6dB", &src.0);

	let base = export_and_decode_wav(&session.project(), sequence, "vol_base", 48_000, 0x3);
	let base_samples = base.samples();

	assert!(session.add_clip_audio_effect(clip, AUDIO_VOLUME_ID, 0));
	assert!(session.set_clip_audio_effect_param(clip, 0, "volume_in", 0.5));

	let scaled = export_and_decode_wav(&session.project(), sequence, "vol_half", 48_000, 0x3);
	let scaled_samples = scaled.samples();

	let expected_db = 20.0 * 0.5f32.log10(); // -6.0206 dB
	for ch in 0..2 {
		let base_peak = channel_peak(&base_samples, 2, ch, 0, 48_000);
		let scaled_peak = channel_peak(&scaled_samples, 2, ch, 0, 48_000);
		let base_rms = channel_rms(&base_samples, 2, ch, 0, 48_000);
		let scaled_rms = channel_rms(&scaled_samples, 2, ch, 0, 48_000);
		let peak_db = db_diff(scaled_peak, base_peak);
		let rms_db = db_diff(scaled_rms, base_rms);
		assert!(
			(peak_db - expected_db).abs() < 0.15,
			"ch{ch} peak drop {peak_db:.3} dB != {expected_db:.3} dB"
		);
		assert!(
			(rms_db - expected_db).abs() < 0.15,
			"ch{ch} rms drop {rms_db:.3} dB != {expected_db:.3} dB"
		);
	}
}

#[test]
fn pan_hard_left_and_right_isolate_channels_in_export() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	let src = write_wav_fixture("pan_src", 48_000, 0x3, 440.0, 0.5);
	let (session, sequence, clip) = setup_audio_sequence("PanIsolation", &src.0);

	assert!(session.set_clip_pan(clip, -1.0));
	let left =
		export_and_decode_wav(&session.project(), sequence, "pan_left", 48_000, 0x3).samples();
	let expected_rms = 0.5 / 2.0f32.sqrt();
	assert!((channel_rms(&left, 2, 0, 0, 48_000) - expected_rms).abs() < 0.02);
	assert!(channel_peak(&left, 2, 1, 0, 48_000) < 1e-3);

	assert!(session.set_clip_pan(clip, 1.0));
	let right =
		export_and_decode_wav(&session.project(), sequence, "pan_right", 48_000, 0x3).samples();
	assert!(channel_peak(&right, 2, 0, 0, 48_000) < 1e-3);
	assert!((channel_rms(&right, 2, 1, 0, 48_000) - expected_rms).abs() < 0.02);
}

#[test]
fn fade_in_and_fade_out_produce_expected_boundary_ramps() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	let src = write_wav_fixture("fade_src", 48_000, 0x3, 440.0, 0.5);
	let (session, sequence, clip) = setup_audio_sequence("FadeRamp", &src.0);
	assert!(session.set_clip_fade(clip, Rational::new(1, 4), Rational::new(1, 4)));

	let samples =
		export_and_decode_wav(&session.project(), sequence, "fade_out", 48_000, 0x3).samples();

	let (s0, e0) = frame_range(48_000, 0.0, 0.005);
	let (s1, e1) = frame_range(48_000, 0.05, 0.10);
	let (s2, e2) = frame_range(48_000, 0.15, 0.20);
	let (sm, em) = frame_range(48_000, 0.35, 0.65);
	let (s3, e3) = frame_range(48_000, 0.80, 0.85);
	let (s4, e4) = frame_range(48_000, 0.90, 0.95);
	let (sf, ef) = frame_range(48_000, 0.995, 1.0);

	assert!(channel_peak(&samples, 2, 0, s0, e0) < 0.03);
	let r1 = channel_rms(&samples, 2, 0, s1, e1);
	let r2 = channel_rms(&samples, 2, 0, s2, e2);
	let rm = channel_rms(&samples, 2, 0, sm, em);
	let r3 = channel_rms(&samples, 2, 0, s3, e3);
	let r4 = channel_rms(&samples, 2, 0, s4, e4);
	assert!(
		r1 < r2 && r2 < rm,
		"fade-in must ramp up: {r1} < {r2} < {rm}"
	);
	assert!(
		db_diff(rm, 0.5 / 2.0f32.sqrt()).abs() < 0.2,
		"steady middle RMS must match unattenuated source: {rm}"
	);
	assert!(
		rm > r3 && r3 > r4,
		"fade-out must ramp down: {rm} > {r3} > {r4}"
	);
	assert!(channel_peak(&samples, 2, 0, sf, ef) < 0.03);
}

#[test]
fn effect_chain_ordering_is_respected_end_to_end() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	let src = write_wav_fixture("order_src", 48_000, 0x3, 440.0, 0.5);

	// Part A: Volume -> Pan vs Pan -> Volume chain persistence and output.
	for (tag, first, first_param, first_val, second, second_param, second_val) in [
		(
			"vol_pan",
			AUDIO_VOLUME_ID,
			"volume_in",
			0.5,
			AUDIO_PAN_ID,
			"panning_in",
			0.5,
		),
		(
			"pan_vol",
			AUDIO_PAN_ID,
			"panning_in",
			0.5,
			AUDIO_VOLUME_ID,
			"volume_in",
			0.5,
		),
	] {
		let (session, sequence, clip) = setup_audio_sequence(tag, &src.0);
		assert!(session.add_clip_audio_effect(clip, first, 0));
		assert!(session.set_clip_audio_effect_param(clip, 0, first_param, first_val));
		assert!(session.add_clip_audio_effect(clip, second, 1));
		assert!(session.set_clip_audio_effect_param(clip, 1, second_param, second_val));
		let state = session.clip_audio(clip).expect("clip audio");
		assert_eq!(state.effects[0].type_id, first);
		assert_eq!(state.effects[1].type_id, second);

		let samples =
			export_and_decode_wav(&session.project(), sequence, tag, 48_000, 0x3).samples();
		let peak_l = channel_peak(&samples, 2, 0, 0, 48_000);
		let peak_r = channel_peak(&samples, 2, 1, 0, 48_000);
		assert!((peak_l - 0.125).abs() < 0.01, "{tag} L peak {peak_l}");
		assert!((peak_r - 0.25).abs() < 0.01, "{tag} R peak {peak_r}");
	}

	// Part B: non-commutative ordering (Volume -> Limiter vs Limiter -> Volume).
	let (s_lim_last, seq_a, clip_a) = setup_audio_sequence("vol_then_lim", &src.0);
	assert!(s_lim_last.add_clip_audio_effect(clip_a, AUDIO_VOLUME_ID, 0));
	assert!(s_lim_last.set_clip_audio_effect_param(clip_a, 0, "volume_in", 2.0));
	assert!(s_lim_last.add_clip_audio_effect(clip_a, AUDIO_LIMITER_ID, 1));
	assert!(s_lim_last.set_clip_audio_effect_param(clip_a, 1, "ceiling_db", -12.0));
	let samples_a =
		export_and_decode_wav(&s_lim_last.project(), seq_a, "vol_then_lim", 48_000, 0x3).samples();
	let peak_a = channel_peak(&samples_a, 2, 0, 0, 48_000);
	let ceiling = 10f32.powf(-12.0 / 20.0);
	assert!(
		peak_a <= ceiling + 0.01,
		"Volume -> Limiter must stay under ceiling {ceiling:.3}, got {peak_a:.3}"
	);

	let (s_vol_last, seq_b, clip_b) = setup_audio_sequence("lim_then_vol", &src.0);
	assert!(s_vol_last.add_clip_audio_effect(clip_b, AUDIO_LIMITER_ID, 0));
	assert!(s_vol_last.set_clip_audio_effect_param(clip_b, 0, "ceiling_db", -12.0));
	assert!(s_vol_last.add_clip_audio_effect(clip_b, AUDIO_VOLUME_ID, 1));
	assert!(s_vol_last.set_clip_audio_effect_param(clip_b, 1, "volume_in", 2.0));
	let samples_b =
		export_and_decode_wav(&s_vol_last.project(), seq_b, "lim_then_vol", 48_000, 0x3).samples();
	let peak_b = channel_peak(&samples_b, 2, 0, 0, 48_000);
	assert!(
		peak_b > 0.45,
		"Limiter -> Volume must apply post-limiter gain above ceiling, got {peak_b:.3}"
	);
}

#[test]
fn sample_rate_and_channel_layout_conversions_preserve_frames_and_energy() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	let sine_rms = 0.5 / 2.0f32.sqrt();
	let cases = [
		(
			"48s_to_44s",
			48_000,
			0x3u64,
			44_100,
			0x3u64,
			sine_rms,
			false,
		),
		(
			"44s_to_48s",
			44_100,
			0x3u64,
			48_000,
			0x3u64,
			sine_rms,
			false,
		),
		// FFmpeg swr downmixes correlated stereo at 1/sqrt(2) per channel (M RMS = 0.5).
		("48s_to_48m", 48_000, 0x3u64, 48_000, 0x4u64, 0.5f32, false),
		// FFmpeg swr upmixes mono to stereo at -3 dB per channel (L^2 + R^2 = M^2).
		(
			"48m_to_48s",
			48_000,
			0x4u64,
			48_000,
			0x3u64,
			sine_rms / 2.0f32.sqrt(),
			true,
		),
	];

	for (tag, src_rate, src_layout, dst_rate, dst_layout, expected_rms, check_lr_equal) in cases {
		let src = write_wav_fixture(tag, src_rate, src_layout, 440.0, 0.5);
		let (session, sequence, _) = setup_audio_sequence(tag, &src.0);
		let dst_channels = dst_layout.count_ones() as usize;

		let rendered = render_sequence_block(&session.project(), sequence, dst_rate, dst_layout);
		assert_eq!(rendered.info().sample_rate, dst_rate);
		assert_eq!(rendered.info().channel_count, dst_channels as i32);
		assert_eq!(rendered.frame_count(), dst_rate as usize);

		let decoded = export_and_decode_wav(
			&session.project(),
			sequence,
			&format!("{tag}_out"),
			dst_rate,
			dst_layout,
		);
		assert_eq!(decoded.info().sample_rate, dst_rate);
		assert_eq!(decoded.info().channel_count, dst_channels as i32);
		assert_eq!(decoded.frame_count(), dst_rate as usize);

		for block_samples in [rendered.samples(), decoded.samples()] {
			assert!(
				block_samples
					.iter()
					.all(|s| s.is_finite() && s.abs() <= 1.0),
				"{tag}: invalid or clipped sample"
			);
			let (ss, se) = frame_range(dst_rate, 0.1, 0.9);
			let (gs, ge) = frame_range(dst_rate, 0.05, 0.95);
			for ch in 0..dst_channels {
				let rms = channel_rms(&block_samples, dst_channels, ch, ss, se);
				assert!(
					db_diff(rms, expected_rms).abs() < 0.5,
					"{tag} ch{ch}: rms {rms:.4} differs from expected {expected_rms:.4}"
				);
				let delta = max_step_delta(&block_samples, dst_channels, ch, gs, ge);
				assert!(delta < 0.15, "{tag} ch{ch}: discontinuity step {delta}");
			}
			if check_lr_equal {
				let max_diff = (0..dst_rate as usize)
					.map(|f| (block_samples[f * 2] - block_samples[f * 2 + 1]).abs())
					.fold(0.0f32, f32::max);
				assert!(max_diff < 1e-3, "{tag}: mono upmix L/R diff {max_diff}");
			}
		}
	}
}

#[test]
fn preview_render_audio_and_wav_m4a_exports_match_and_unknown_effect_bypasses() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	let src = write_wav_fixture("parity_src", 48_000, 0x3, 440.0, 0.5);
	let (session, sequence, clip) = setup_audio_sequence("Parity", &src.0);
	assert!(session.set_clip_gain(clip, 0.8));
	assert!(session.set_clip_pan(clip, -0.5));
	assert!(session.add_audio_bus_effect(AUDIO_VOLUME_ID, 0));
	assert!(session.set_audio_bus_effect_param(0, "volume_in", 0.75));

	let preview_session = EditorSession::from_project(session.project()).expect("preview session");
	let program =
		PreviewSession::program(preview_session, sequence, (16, 16)).expect("program preview");
	let preview_req = program.request_audio(1.0).expect("request preview audio");
	assert!(preview_req.wait(), "preview audio wait");
	let preview_samples = preview_req.take().expect("take preview").block.samples();

	let rendered = render_sequence_block(&session.project(), sequence, 48_000, 0x3);
	let render_samples = rendered.samples();
	assert_eq!(preview_samples.len(), render_samples.len());
	let max_preview_diff = max_abs_diff(&preview_samples, &render_samples);
	assert!(
		max_preview_diff < 1e-6,
		"preview_audio and task::render_audio diverged by {max_preview_diff}"
	);

	let wav_samples =
		export_and_decode_wav(&session.project(), sequence, "parity_wav", 48_000, 0x3).samples();
	let max_wav_diff = max_abs_diff(&render_samples, &wav_samples);
	assert!(
		max_wav_diff < 1e-3,
		"WAV export diverged from render_audio by {max_wav_diff}"
	);
	for ch in 0..2 {
		let r_rms = channel_rms(&render_samples, 2, ch, 0, 48_000);
		let w_rms = channel_rms(&wav_samples, 2, ch, 0, 48_000);
		assert!(db_diff(w_rms, r_rms).abs() < 0.05);
	}

	let m4a = temp_path("parity_m4a", "m4a");
	export_audio_only(
		&session.project(),
		sequence,
		&m4a.0,
		Format::MPEG4Audio,
		Codec::AAC,
		48_000,
		0x3,
		192_000,
	);
	let m4a_samples = decode_audio_file(&m4a.0, 48_000, 0x3).samples();
	let (ms, me) = frame_range(48_000, 0.15, 0.85);
	for ch in 0..2 {
		let r_rms = channel_rms(&render_samples, 2, ch, ms, me);
		let m_rms = channel_rms(&m4a_samples, 2, ch, ms, me);
		let r_peak = channel_peak(&render_samples, 2, ch, ms, me);
		let m_peak = channel_peak(&m4a_samples, 2, ch, ms, me);
		assert!(
			db_diff(m_rms, r_rms).abs() < 0.5,
			"M4A ch{ch} steady RMS {m_rms:.4} vs {r_rms:.4}"
		);
		assert!(
			(m_peak - r_peak).abs() < 0.08,
			"M4A ch{ch} steady peak {m_peak:.4} vs {r_peak:.4}"
		);
	}

	// Unknown effect must bypass safely without changing the output across preview/render/export.
	assert!(session.add_clip_audio_effect(clip, "com.example.unknown-audio-e2e", 0));

	let preview_req_u = program.request_audio(1.0).expect("preview with unknown");
	assert!(preview_req_u.wait());
	let preview_u = preview_req_u
		.take()
		.expect("take preview unknown")
		.block
		.samples();
	let render_u = render_sequence_block(&session.project(), sequence, 48_000, 0x3).samples();
	let wav_u = export_and_decode_wav(&session.project(), sequence, "parity_unknown", 48_000, 0x3)
		.samples();

	let diff_preview_u = max_abs_diff(&preview_u, &render_samples);
	let diff_render_u = max_abs_diff(&render_u, &render_samples);
	let diff_wav_u = max_abs_diff(&wav_u, &render_samples);
	assert!(diff_preview_u < 1e-6);
	assert!(diff_render_u < 1e-6);
	assert!(diff_wav_u < 1e-3);
}

#[test]
fn loudness_normalization_targets_lufs_guards_peak_and_roundtrips_undo() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	// Silence and invalid inputs fail cleanly without mutating the bus or undo stack.
	let empty_session = EditorSession::new().expect("empty session");
	let _empty_seq = empty_session.create_sequence("Silence").expect("empty seq");
	quercus_engine_rs::node::undo_clear();
	let baseline_undo = quercus_engine_rs::node::undo_count();
	assert_eq!(
		empty_session.normalize_loudness(one_sec(), -14.0, Some(-1.0)),
		None
	);
	assert_eq!(
		empty_session.normalize_loudness(one_sec(), f64::NAN, Some(-1.0)),
		None
	);
	assert_eq!(
		empty_session.normalize_loudness(one_sec(), -14.0, Some(f64::INFINITY)),
		None
	);
	assert!(empty_session.audio_bus_effects().is_empty());
	assert_eq!(quercus_engine_rs::node::undo_count(), baseline_undo);

	// Sequence normalization: quiet 1 kHz sine -> -14 LUFS, then re-normalize to -23 LUFS.
	let quiet = write_wav_fixture("norm_quiet", 48_000, 0x3, 1_000.0, 0.1);
	let (session, sequence, clip) = setup_audio_sequence("NormalizeSeq", &quiet.0);
	quercus_engine_rs::node::undo_clear();

	let before = session.measure_loudness(one_sec()).expect("before");
	assert!(before.integrated_lufs < -18.0);

	assert_eq!(
		session.normalize_loudness(one_sec(), f64::NAN, None),
		None,
		"non-finite target must be rejected"
	);
	assert_eq!(
		session.normalize_loudness(one_sec(), -14.0, Some(f64::NAN)),
		None,
		"non-finite ceiling must be rejected"
	);

	let norm_14 = session
		.normalize_loudness(one_sec(), -14.0, Some(-1.0))
		.expect("normalize to -14 LUFS");
	assert!(!norm_14.peak_clamped);
	assert!(norm_14.applied);
	assert!((norm_14.measured_lufs - before.integrated_lufs).abs() < 1e-6);
	assert!(norm_14.gain_db > 0.0);
	assert_eq!(session.audio_bus_effects().len(), 1);

	let after_14 = session.measure_loudness(one_sec()).expect("after -14");
	assert!(
		(after_14.integrated_lufs - (-14.0)).abs() < 0.2,
		"expected ~-14 LUFS, got {}",
		after_14.integrated_lufs
	);
	assert!(after_14.peak_dbfs <= -1.0 + 0.1);

	// Re-normalizing to -23 LUFS updates the trailing Volume in place.
	let norm_23 = session
		.normalize_loudness(one_sec(), -23.0, Some(-1.0))
		.expect("normalize to -23 LUFS");
	assert!(!norm_23.peak_clamped);
	assert!(norm_23.gain_db < 0.0);
	assert_eq!(session.audio_bus_effects().len(), 1);
	let after_23 = session.measure_loudness(one_sec()).expect("after -23");
	assert!(
		(after_23.integrated_lufs - (-23.0)).abs() < 0.2,
		"expected ~-23 LUFS, got {}",
		after_23.integrated_lufs
	);

	// Undo/redo round-trip for sequence normalization (before decode_audio_file
	// pushes an unrelated Import Footage row onto the global undo stack).
	assert!(quercus_engine_rs::node::undo());
	let undone_14 = session.measure_loudness(one_sec()).expect("undone to -14");
	assert!((undone_14.integrated_lufs - (-14.0)).abs() < 0.2);

	assert!(quercus_engine_rs::node::undo());
	assert!(session.audio_bus_effects().is_empty());
	let undone_orig = session.measure_loudness(one_sec()).expect("undone to orig");
	assert!((undone_orig.integrated_lufs - before.integrated_lufs).abs() < 0.1);

	assert!(quercus_engine_rs::node::redo());
	let redone_14 = session.measure_loudness(one_sec()).expect("redone to -14");
	assert!((redone_14.integrated_lufs - (-14.0)).abs() < 0.2);

	// Two-pass export inherits the normalized master bus automatically.
	let exported =
		export_and_decode_wav(&session.project(), sequence, "norm_14_wav", 48_000, 0x3).samples();
	let expected_amp = (0.1 * norm_14.linear_gain) as f32;
	let exported_peak = channel_peak(&exported, 2, 0, 4_800, 43_200);
	assert!(
		(exported_peak - expected_amp).abs() < 0.02,
		"exported peak {exported_peak:.4} != expected {expected_amp:.4}"
	);

	// Clear the master bus before testing true-peak ceiling clamping.
	assert!(session.remove_audio_bus_effect(0));
	assert!(session.audio_bus_effects().is_empty());
	quercus_engine_rs::node::undo_clear();

	// True-peak ceiling clamping: pushing toward 0 LUFS with -6 dBFS ceiling clamps boost.
	let clamped = session
		.normalize_loudness(one_sec(), 0.0, Some(-6.0))
		.expect("peak-clamped normalize");
	assert!(clamped.peak_clamped);
	let after_clamped = session.measure_loudness(one_sec()).expect("after clamped");
	assert!(
		after_clamped.peak_dbfs <= -6.0 + 0.2,
		"expected true peak <= -6 dBFS, got {}",
		after_clamped.peak_dbfs
	);
	assert!(quercus_engine_rs::node::undo());

	// Clip-level loudness normalization updates clip gain and round-trips undo/redo.
	assert_eq!(
		session.normalize_clip_loudness(clip, f64::NEG_INFINITY, None),
		None
	);
	let clip_norm = session
		.normalize_clip_loudness(clip, -14.0, Some(-1.0))
		.expect("normalize clip to -14 LUFS");
	assert!(!clip_norm.peak_clamped);
	assert!(clip_norm.applied);
	let normalized_gain = session.clip_audio(clip).expect("clip audio").gain;
	assert!((normalized_gain - clip_norm.linear_gain).abs() < 1e-6);
	let after_clip = session
		.measure_loudness(one_sec())
		.expect("after clip norm");
	assert!(
		(after_clip.integrated_lufs - (-14.0)).abs() < 0.2,
		"expected clip norm ~-14 LUFS, got {}",
		after_clip.integrated_lufs
	);

	assert!(quercus_engine_rs::node::undo());
	assert!((session.clip_audio(clip).expect("clip undo").gain - 1.0).abs() < 1e-9);
	assert!(quercus_engine_rs::node::redo());
	assert!((session.clip_audio(clip).expect("clip redo").gain - normalized_gain).abs() < 1e-9);
}

#[test]
fn loudness_normalization_regression_overloaded_mix_nonlinear_effects_and_noop() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	// 1. Overloaded mix (two in-phase 0.8 tracks summing to 1.6 > 1.0) must measure
	//    unclipped post-bus peak so peak-ceiling protection stays accurate.
	let hot = write_wav_fixture("norm_hot", 48_000, 0x3, 1_000.0, 0.8);
	let (session, _seq, clip0) = setup_audio_sequence("OverloadedMix", &hot.0);
	let footage2 = session
		.project()
		.import_footage(hot.0.to_str().expect("utf-8 hot path"))
		.expect("import second hot track");
	let fps = session
		.snapshot()
		.sequences
		.first()
		.map(|s| s.frame_rate)
		.unwrap_or(Rational::new(25, 1));
	let one_sec_ticks = (fps.num as f64 / fps.den.max(1) as f64).round().max(1.0) as i64;
	let _clip1 = session
		.execute(EditCommand::PlaceFootageClip {
			footage: footage2,
			kind: TrackKind::Audio,
			track_index: 1,
			in_ts: 0,
			out_ts: one_sec_ticks,
			media_in_ts: 0,
		})
		.expect("place second hot clip")
		.primary
		.expect("second clip id");
	quercus_engine_rs::node::undo_clear();

	let overloaded = session
		.normalize_loudness(one_sec(), -2.0, Some(-6.0))
		.expect("normalize overloaded mix");
	assert!(overloaded.applied);
	assert!(overloaded.peak_clamped);
	// True peak of amplitude 1.6 is ~+4.08 dBFS (> 0 dBFS), proving unclipped measurement.
	assert!(
		overloaded.measured_peak_dbfs > 3.5,
		"expected unclipped measured peak > 3.5 dBFS, got {}",
		overloaded.measured_peak_dbfs
	);
	let after_overloaded = session
		.measure_loudness(one_sec())
		.expect("after overloaded");
	assert!(
		after_overloaded.peak_dbfs <= -6.0 + 0.2,
		"expected post-normalization peak <= -6 dBFS, got {}",
		after_overloaded.peak_dbfs
	);

	// 2. f32 underflow / overflow targets (including scaled sample peak overflow) are rejected cleanly.
	let undo_before = quercus_engine_rs::node::undo_count();
	assert_eq!(session.normalize_loudness(one_sec(), -950.0, None), None);
	assert_eq!(session.normalize_loudness(one_sec(), 800.0, None), None);
	assert_eq!(session.normalize_clip_loudness(clip0, -950.0, None), None);
	assert_eq!(quercus_engine_rs::node::undo_count(), undo_before);

	// 3. No-op normalization returns applied == false and pushes 0 undo rows.
	let exact_target = session
		.measure_loudness(one_sec())
		.expect("exact measure")
		.integrated_lufs;
	let noop_seq = session
		.normalize_loudness(one_sec(), exact_target, None)
		.expect("unity no-op");
	assert!(!noop_seq.applied);
	assert_eq!(noop_seq.gain_db, 0.0);
	assert_eq!(noop_seq.linear_gain, 1.0);
	assert_eq!(quercus_engine_rs::node::undo_count(), undo_before);

	// 4. Clip already at 4.0 ceiling normalized toward a louder target is a no-op (applied == false).
	let quiet = write_wav_fixture("norm_cap4", 48_000, 0x3, 1_000.0, 0.02);
	let (cap_session, _cap_seq, cap_clip) = setup_audio_sequence("ClipCap4", &quiet.0);
	assert!(cap_session.set_clip_gain(cap_clip, 4.0));
	quercus_engine_rs::node::undo_clear();
	let cap_undo = quercus_engine_rs::node::undo_count();
	let capped_noop = cap_session
		.normalize_clip_loudness(cap_clip, -6.0, None)
		.expect("already capped clip");
	assert!(!capped_noop.applied);
	assert!((capped_noop.gain_db).abs() < 1e-9);
	assert!((capped_noop.linear_gain - 1.0).abs() < 1e-9);
	assert_eq!(quercus_engine_rs::node::undo_count(), cap_undo);

	// 5. Clip with enabled Limiter is rejected without pushing an undo row;
	//    disabling the Limiter allows clip normalization to succeed.
	assert!(cap_session.set_clip_gain(cap_clip, 1.0));
	assert!(cap_session.add_clip_audio_effect(cap_clip, AUDIO_LIMITER_ID, 0));
	quercus_engine_rs::node::undo_clear();
	let lim_undo = quercus_engine_rs::node::undo_count();
	assert_eq!(
		cap_session.normalize_clip_loudness(cap_clip, -14.0, Some(-1.0)),
		None
	);
	assert_eq!(quercus_engine_rs::node::undo_count(), lim_undo);

	assert!(cap_session.set_clip_audio_effect_enabled(cap_clip, 0, false));
	let enabled_after_disable = cap_session
		.normalize_clip_loudness(cap_clip, -20.0, Some(-1.0))
		.expect("disabled limiter allows clip normalization");
	assert!(enabled_after_disable.applied);
}

#[test]
fn track_audio_effects_parity_isolation_ordering_and_mute_solo() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	// --- 1. Preview / Export / Loudness parity with track-level effects ---
	let tone = write_wav_fixture("track_fx_tone", 48_000, 0x3, 1_000.0, 0.4);
	let (session, sequence, _clip0) = setup_audio_sequence("TrackFxParity", &tone.0);
	let track0 = session
		.snapshot()
		.sequences
		.first()
		.expect("sequence")
		.tracks
		.iter()
		.find(|t| t.kind == Some(TrackKind::Audio))
		.expect("audio track 0")
		.id;

	let dry_loudness = session.measure_loudness(one_sec()).expect("dry loudness");

	assert!(session.add_track_audio_effect(track0, AUDIO_VOLUME_ID, 0));
	assert!(session.set_track_audio_effect_param(track0, 0, "volume_in", 0.5));

	let preview = render_sequence_block(&session.project(), sequence, 48_000, 0x3);
	let exported =
		export_and_decode_wav(&session.project(), sequence, "track_fx_parity", 48_000, 0x3);
	let wet_loudness = session.measure_loudness(one_sec()).expect("wet loudness");

	let (s_start, s_end) = frame_range(48_000, 0.1, 0.9);
	let preview_rms = channel_rms(&preview.samples(), 2, 0, s_start, s_end);
	let export_rms = channel_rms(&exported.samples(), 2, 0, s_start, s_end);
	assert!(
		(preview_rms - export_rms).abs() < 1e-3,
		"preview/export RMS mismatch with track effect: preview={preview_rms}, export={export_rms}"
	);
	let expected_rms = 0.2 * std::f32::consts::FRAC_1_SQRT_2;
	assert!(
		(preview_rms - expected_rms).abs() < 0.01,
		"expected halved track RMS ~{expected_rms}, got {preview_rms}"
	);
	// Halving linear gain lowers loudness by ~6.02 dB.
	assert!(
		((dry_loudness.integrated_lufs - wet_loudness.integrated_lufs) - 6.02).abs() < 0.3,
		"expected ~6 dB loudness drop, dry={} wet={}",
		dry_loudness.integrated_lufs,
		wet_loudness.integrated_lufs
	);

	// Loudness normalization accounts for active track effects and stays consistent with export.
	let norm = session
		.normalize_loudness(one_sec(), -14.0, Some(-1.0))
		.expect("normalize with track effects");
	assert!(norm.applied);
	let post_norm = session
		.measure_loudness(one_sec())
		.expect("post-norm loudness");
	assert!(
		(post_norm.integrated_lufs - (-14.0)).abs() < 0.5,
		"expected ~-14 LUFS after normalization, got {}",
		post_norm.integrated_lufs
	);
	let norm_preview = render_sequence_block(&session.project(), sequence, 48_000, 0x3);
	let norm_export = export_and_decode_wav(
		&session.project(),
		sequence,
		"track_fx_norm_parity",
		48_000,
		0x3,
	);
	let norm_prev_rms = channel_rms(&norm_preview.samples(), 2, 0, s_start, s_end);
	let norm_exp_rms = channel_rms(&norm_export.samples(), 2, 0, s_start, s_end);
	assert!(
		(norm_prev_rms - norm_exp_rms).abs() < 1e-3,
		"post-norm preview/export mismatch: preview={norm_prev_rms} export={norm_exp_rms}"
	);

	// --- 2. Track isolation & Clip -> Track -> Master-Bus ordering ---
	let iso_tone = write_wav_fixture("track_fx_iso", 48_000, 0x3, 1_000.0, 0.4);
	let (iso, iso_seq, iso_clip0) = setup_audio_sequence("TrackFxIsolation", &iso_tone.0);
	let fps = iso
		.snapshot()
		.sequences
		.first()
		.map(|s| s.frame_rate)
		.unwrap_or(Rational::new(25, 1));
	let one_sec_ticks = (fps.num as f64 / fps.den.max(1) as f64).round().max(1.0) as i64;
	let footage1 = iso
		.project()
		.import_footage(iso_tone.0.to_str().expect("utf-8 iso path"))
		.expect("import second track footage");
	let iso_clip1 = iso
		.execute(EditCommand::PlaceFootageClip {
			footage: footage1,
			kind: TrackKind::Audio,
			track_index: 1,
			in_ts: 0,
			out_ts: one_sec_ticks,
			media_in_ts: 0,
		})
		.expect("place track 1 clip")
		.primary
		.expect("track 1 clip id");

	let audio_tracks: Vec<NodeId> = iso
		.snapshot()
		.sequences
		.first()
		.expect("iso sequence")
		.tracks
		.iter()
		.filter(|t| t.kind == Some(TrackKind::Audio))
		.map(|t| t.id)
		.collect();
	assert!(audio_tracks.len() >= 2);
	let t0 = audio_tracks[0];
	let t1 = audio_tracks[1];

	// Route clip 0 hard-left (L only) and clip 1 hard-right (R only) so each
	// track's signal is independently observable in stereo channels.
	assert!(iso.set_clip_pan(iso_clip0, -1.0));
	assert!(iso.set_clip_pan(iso_clip1, 1.0));

	// Non-commutative Clip -> Track -> Master-Bus chain on track 0:
	// Clip 0: 0.4 * clip Volume(2.5) = 1.0 on L (0 on R).
	// Track 0: Limiter ceiling_db = -6.0 (~0.501 linear) caps L to ~0.501 without affecting R!
	// Master Bus: Volume(0.5) halves both L (~0.25) and R (0.4 * 0.5 = 0.20).
	assert!(iso.add_clip_audio_effect(iso_clip0, AUDIO_VOLUME_ID, 0));
	assert!(iso.set_clip_audio_effect_param(iso_clip0, 0, "volume_in", 2.5));
	assert!(iso.add_track_audio_effect(t0, AUDIO_LIMITER_ID, 0));
	assert!(iso.set_track_audio_effect_param(t0, 0, "ceiling_db", -6.0));
	assert!(iso.add_audio_bus_effect(AUDIO_VOLUME_ID, 0));
	assert!(iso.set_audio_bus_effect_param(0, "volume_in", 0.5));

	let ordered = render_sequence_block(&iso.project(), iso_seq, 48_000, 0x3);
	let samples = ordered.samples();
	let peak_l = channel_peak(&samples, 2, 0, s_start, s_end);
	let peak_r = channel_peak(&samples, 2, 1, s_start, s_end);
	// L: clip(1.0) -> track limiter(~0.501) -> master volume(0.5) => ~0.251.
	// (If master volume ran before track limiter, L would be ~0.50 instead!)
	assert!(
		(peak_l - 0.251).abs() < 0.03,
		"expected L peak ~0.251 from Clip->Track->Master order, got {peak_l}"
	);
	// R: track 1 has no track limiter -> 0.4 * master volume(0.5) = 0.20.
	assert!(
		(peak_r - 0.20).abs() < 0.02,
		"expected R peak ~0.20 unaffected by track 0 limiter, got {peak_r}"
	);

	// --- 3. Muted / non-solo track with track effects contributes zero output ---
	iso.execute(EditCommand::SetTrackMuted {
		track: t0,
		muted: true,
	})
	.expect("mute track 0");
	let muted_block = render_sequence_block(&iso.project(), iso_seq, 48_000, 0x3);
	assert!(
		channel_peak(&muted_block.samples(), 2, 0, s_start, s_end) < 1e-6,
		"muted track with track effects must contribute zero on L"
	);
	assert!(
		(channel_peak(&muted_block.samples(), 2, 1, s_start, s_end) - 0.20).abs() < 0.02,
		"unmuted track 1 must remain audible"
	);

	// Unmute track 0, solo track 1: non-solo track 0 with track effects must contribute zero.
	iso.execute(EditCommand::SetTrackMuted {
		track: t0,
		muted: false,
	})
	.expect("unmute track 0");
	iso.execute(EditCommand::SetTrackSolo {
		track: t1,
		solo: true,
	})
	.expect("solo track 1");
	let solo_block = render_sequence_block(&iso.project(), iso_seq, 48_000, 0x3);
	assert!(
		channel_peak(&solo_block.samples(), 2, 0, s_start, s_end) < 1e-6,
		"non-solo track with track effects must contribute zero on L"
	);
	assert!(
		(channel_peak(&solo_block.samples(), 2, 1, s_start, s_end) - 0.20).abs() < 0.02,
		"soloed track 1 must remain audible"
	);

	// Muting soloed track 1 leaves no audible track at all: exact silence.
	iso.execute(EditCommand::SetTrackMuted {
		track: t1,
		muted: true,
	})
	.expect("mute soloed track 1");
	let silent_block = render_sequence_block(&iso.project(), iso_seq, 48_000, 0x3);
	assert!(
		silent_block.samples().iter().all(|&s| s == 0.0),
		"when no track is audible, output must be exact 0.0 silence"
	);
}

#[test]
fn audio_keyframe_snapshots_roundtrip_exactly_through_ove() {
	use KeyframeInterpolation::{Bezier, Hold, Linear};

	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();
	let src = write_constant_wav_fixture("kf_read_src", 48_000, 0x3, 0.5);
	let (session, _, clip) = setup_audio_sequence("KeyframeRead", &src.0);
	assert!(session.add_clip_audio_effect(clip, AUDIO_VOLUME_ID, 0));
	assert!(session.add_clip_audio_effect(clip, AUDIO_PAN_ID, 1));
	let targets = [
		(None, "audio_gain", Rational::new(0, 1), 0.875, Hold),
		(
			Some(0),
			"volume_in",
			Rational::new(1001, 30_000),
			1.234567890123,
			Bezier,
		),
		(Some(1), "panning_in", Rational::new(13, 7), -0.625, Linear),
	];
	let bezier_in = (-0.125, 0.25);
	let bezier_out = (0.375, -0.5);
	for (index, input, time, value, mode) in targets {
		assert!(session.upsert_clip_audio_keyframe(
			clip, index, input, time, value, mode, bezier_in, bezier_out,
		));
	}
	let (_ove, reopened, _, clip) =
		save_and_reopen_sequence_and_clip(session, "kf_read_proj", "KeyframeRead");
	for (index, input, time, value, mode) in targets {
		let keys = reopened
			.clip_audio_keyframes(clip, index, input)
			.expect(input);
		assert_eq!(keys.len(), 1, "{input}");
		let key = &keys[0];
		assert_eq!(key.time, time, "{input}");
		assert_eq!(key.value.pod.unwrap().f[0], value, "{input}");
		assert_eq!(key.interpolation, mode, "{input}");
		assert_eq!(key.bezier_in, bezier_in, "{input}");
		assert_eq!(key.bezier_out, bezier_out, "{input}");
	}
}

#[test]
fn audio_keyframe_base_gain_ramp_persists_and_matches_across_render_paths() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	const RATE: i32 = 48_000;
	const LAYOUT: u64 = 0x3;
	const CHANNELS: usize = 2;
	const AMP: f64 = 0.5;

	let src = write_constant_wav_fixture("kf_gain_src", RATE, LAYOUT, AMP as f32);
	let (session, _sequence, clip) = setup_audio_sequence("KeyframeBaseGain", &src.0);

	assert!(session.upsert_clip_audio_keyframe(
		clip,
		None,
		"audio_gain",
		Rational::new(0, 1),
		1.0,
		KeyframeInterpolation::Linear,
		(0.0, 0.0),
		(0.0, 0.0),
	));
	assert!(session.upsert_clip_audio_keyframe(
		clip,
		None,
		"audio_gain",
		Rational::new(1, 1),
		0.0,
		KeyframeInterpolation::Linear,
		(0.0, 0.0),
		(0.0, 0.0),
	));

	let (_ove, reopened, sequence, _reloaded_clip) =
		save_and_reopen_sequence_and_clip(session, "kf_gain_proj", "KeyframeBaseGain");
	let project = reopened.project();

	// 1. Full preview audio output.
	let preview_samples = render_preview_one_sec(&reopened, sequence);
	// 2. Full render_audio output.
	let rendered = render_sequence_block(&project, sequence, RATE, LAYOUT);
	assert_eq!(rendered.frame_count(), RATE as usize);
	let render_samples = rendered.samples();
	// 3. Adjacent chunked render_audio stitched across non-integer sample boundaries
	//    (1001/30000 -> 1601.6 frames, 7007/10000 -> 33633.6 frames) and the
	//    midpoint (1/2 -> 24000 frames).
	let boundaries = [
		Rational::new(0, 1),
		Rational::new(1001, 30_000),
		Rational::new(1, 2),
		Rational::new(7007, 10_000),
		Rational::new(1, 1),
	];
	let (chunked_samples, split_frames) =
		render_sequence_chunked(&project, sequence, &boundaries, RATE, LAYOUT);
	assert_eq!(split_frames, vec![1_602, 24_000, 33_634]);
	// 4. PCM WAV export and decode.
	let wav_block = export_and_decode_wav(&project, sequence, "kf_gain_export", RATE, LAYOUT);
	assert_eq!(wav_block.frame_count(), RATE as usize);
	let wav_samples = wav_block.samples();

	assert_eq!(preview_samples.len(), RATE as usize * CHANNELS);
	assert_eq!(render_samples.len(), RATE as usize * CHANNELS);
	assert_eq!(chunked_samples.len(), RATE as usize * CHANNELS);
	assert_eq!(wav_samples.len(), RATE as usize * CHANNELS);

	let preview_diff = max_abs_diff(&preview_samples, &render_samples);
	let chunked_diff = max_abs_diff(&chunked_samples, &render_samples);
	let wav_diff = max_abs_diff(&wav_samples, &render_samples);
	assert!(
		preview_diff < 1e-6,
		"preview vs render_audio diverged by {preview_diff}"
	);
	assert!(
		chunked_diff < 1e-6,
		"chunked vs full render_audio diverged by {chunked_diff}"
	);
	assert!(
		wav_diff < 1e-3,
		"PCM WAV export vs render_audio diverged by {wav_diff}"
	);

	// Analytical envelope check: 0.5 * (1.0 - i / 48000.0) on both channels.
	let expected_at = |frame: usize| (AMP * (1.0 - frame as f64 / RATE as f64)) as f32;
	for (label, samples, tol) in [
		("preview", &preview_samples, 1e-6f32),
		("render_audio", &render_samples, 1e-6f32),
		("chunked_render_audio", &chunked_samples, 1e-6f32),
		("wav_export", &wav_samples, 1e-3f32),
	] {
		assert_all_finite(samples, label);
		let mut max_err = 0.0f32;
		for frame in 0..RATE as usize {
			let expected = expected_at(frame);
			for ch in 0..CHANNELS {
				let err = (samples[frame * CHANNELS + ch] - expected).abs();
				max_err = max_err.max(err);
			}
		}
		assert!(
			max_err < tol,
			"{label}: max envelope error {max_err} >= {tol}"
		);

		// Early window: starts at full 0.5 amplitude.
		for ch in 0..CHANNELS {
			assert!(
				(samples[ch] - 0.5).abs() < tol,
				"{label} ch{ch} frame 0 = {}",
				samples[ch]
			);
			// Midpoint: half of input amplitude (~0.25).
			let mid = samples[24_000 * CHANNELS + ch];
			assert!(
				(mid - 0.25).abs() < tol,
				"{label} ch{ch} midpoint = {mid} (expected ~0.25)"
			);
			// Tail window: approaches silence cleanly.
			let tail_peak = channel_peak(samples, CHANNELS, ch, 47_900, 48_000);
			assert!(tail_peak < 0.002, "{label} ch{ch} tail peak = {tail_peak}");
			let last = samples[(RATE as usize - 1) * CHANNELS + ch];
			assert!(
				(last - expected_at(RATE as usize - 1)).abs() < tol,
				"{label} ch{ch} last frame = {last}"
			);
		}
	}

	// Cross-chunk boundary continuity & per-sample accuracy around every split frame.
	let expected_step = (AMP / RATE as f64) as f32;
	for &split in &split_frames {
		let start = split.saturating_sub(4);
		let end = (split + 4).min(RATE as usize);
		for ch in 0..CHANNELS {
			for frame in start..end {
				let sample = chunked_samples[frame * CHANNELS + ch];
				let expected = expected_at(frame);
				assert!(
					(sample - expected).abs() < 1e-6,
					"chunk boundary {split} ch{ch} frame {frame}: got {sample}, expected {expected}"
				);
			}
			let step = max_step_delta(&chunked_samples, CHANNELS, ch, start, end);
			assert!(
				(step - expected_step).abs() < 1e-5,
				"chunk boundary {split} ch{ch}: step delta {step} != expected slope {expected_step}"
			);
		}
	}
}

#[test]
fn audio_keyframe_volume_and_pan_effects_persist_and_match_across_render_paths() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	const RATE: i32 = 48_000;
	const LAYOUT: u64 = 0x3;
	const CHANNELS: usize = 2;
	const AMP: f64 = 0.5;

	let src = write_constant_wav_fixture("kf_fx_src", RATE, LAYOUT, AMP as f32);
	let (session, _sequence, clip) = setup_audio_sequence("KeyframeVolPan", &src.0);

	// Volume ramps linearly 0.5 -> 1.5; Pan sweeps linearly -1.0 (left) -> +1.0 (right).
	assert!(session.add_clip_audio_effect(clip, AUDIO_VOLUME_ID, 0));
	assert!(session.upsert_clip_audio_keyframe(
		clip,
		Some(0),
		"volume_in",
		Rational::new(0, 1),
		0.5,
		KeyframeInterpolation::Linear,
		(0.0, 0.0),
		(0.0, 0.0),
	));
	assert!(session.upsert_clip_audio_keyframe(
		clip,
		Some(0),
		"volume_in",
		Rational::new(1, 1),
		1.5,
		KeyframeInterpolation::Linear,
		(0.0, 0.0),
		(0.0, 0.0),
	));
	assert!(session.add_clip_audio_effect(clip, AUDIO_PAN_ID, 1));
	assert!(session.upsert_clip_audio_keyframe(
		clip,
		Some(1),
		"panning_in",
		Rational::new(0, 1),
		-1.0,
		KeyframeInterpolation::Linear,
		(0.0, 0.0),
		(0.0, 0.0),
	));
	assert!(session.upsert_clip_audio_keyframe(
		clip,
		Some(1),
		"panning_in",
		Rational::new(1, 1),
		1.0,
		KeyframeInterpolation::Linear,
		(0.0, 0.0),
		(0.0, 0.0),
	));

	let (_ove, reopened, sequence, reloaded_clip) =
		save_and_reopen_sequence_and_clip(session, "kf_fx_proj", "KeyframeVolPan");
	let state = reopened
		.clip_audio(reloaded_clip)
		.expect("reloaded clip audio");
	assert_eq!(state.effects.len(), 2);
	assert_eq!(state.effects[0].type_id, AUDIO_VOLUME_ID);
	assert_eq!(state.effects[1].type_id, AUDIO_PAN_ID);

	let project = reopened.project();
	let preview_samples = render_preview_one_sec(&reopened, sequence);
	let render_samples = render_sequence_block(&project, sequence, RATE, LAYOUT).samples();
	let boundaries = [
		Rational::new(0, 1),
		Rational::new(1001, 30_000),
		Rational::new(1, 2),
		Rational::new(7007, 10_000),
		Rational::new(1, 1),
	];
	let (chunked_samples, split_frames) =
		render_sequence_chunked(&project, sequence, &boundaries, RATE, LAYOUT);
	assert_eq!(split_frames, vec![1_602, 24_000, 33_634]);
	let wav_samples =
		export_and_decode_wav(&project, sequence, "kf_fx_export", RATE, LAYOUT).samples();

	assert_eq!(preview_samples.len(), RATE as usize * CHANNELS);
	assert_eq!(render_samples.len(), RATE as usize * CHANNELS);
	assert_eq!(chunked_samples.len(), RATE as usize * CHANNELS);
	assert_eq!(wav_samples.len(), RATE as usize * CHANNELS);

	assert!(max_abs_diff(&preview_samples, &render_samples) < 1e-6);
	assert!(max_abs_diff(&chunked_samples, &render_samples) < 1e-6);
	assert!(max_abs_diff(&wav_samples, &render_samples) < 1e-3);

	let expected_lr = |frame: usize| -> (f32, f32) {
		let t = frame as f64 / RATE as f64;
		let v = AMP * (0.5 + t);
		let pan = -1.0 + 2.0 * t;
		let l = if pan > 0.0 { v * (1.0 - pan) } else { v };
		let r = if pan < 0.0 { v * (1.0 + pan) } else { v };
		(l as f32, r as f32)
	};

	for (label, samples, tol) in [
		("preview", &preview_samples, 1e-6f32),
		("render_audio", &render_samples, 1e-6f32),
		("chunked_render_audio", &chunked_samples, 1e-6f32),
		("wav_export", &wav_samples, 1e-3f32),
	] {
		assert_all_finite(samples, label);
		let mut max_err = 0.0f32;
		for frame in 0..RATE as usize {
			let (el, er) = expected_lr(frame);
			max_err = max_err
				.max((samples[frame * CHANNELS] - el).abs())
				.max((samples[frame * CHANNELS + 1] - er).abs());
		}
		assert!(
			max_err < tol,
			"{label}: Volume/Pan max envelope error {max_err} >= {tol}"
		);

		// Start (pan = -1, vol = 0.5): L = 0.25, R = 0.0.
		assert!((samples[0] - 0.25).abs() < tol, "{label} start L");
		assert!(samples[1].abs() < tol, "{label} start R");
		// Midpoint (pan = 0, vol = 1.0): L = 0.5, R = 0.5.
		assert!(
			(samples[24_000 * CHANNELS] - 0.5).abs() < tol,
			"{label} mid L"
		);
		assert!(
			(samples[24_000 * CHANNELS + 1] - 0.5).abs() < tol,
			"{label} mid R"
		);
		// End (pan ~= +1, vol ~= 1.5): L ~= 0.0, R ~= 0.75.
		let last_base = (RATE as usize - 1) * CHANNELS;
		let (end_l, end_r) = expected_lr(RATE as usize - 1);
		assert!((samples[last_base] - end_l).abs() < tol, "{label} end L");
		assert!(
			(samples[last_base + 1] - end_r).abs() < tol,
			"{label} end R"
		);
	}

	for &split in &split_frames {
		let start = split.saturating_sub(4);
		let end = (split + 4).min(RATE as usize);
		for ch in 0..CHANNELS {
			let step = max_step_delta(&chunked_samples, CHANNELS, ch, start, end);
			assert!(
				step < 1e-4,
				"Volume/Pan chunk boundary {split} ch{ch} discontinuity step {step}"
			);
		}
	}
}

#[test]
fn explicit_sidechain_ducking_e2e_preview_export_save_mute_and_track_remove_undo() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	let music_wav = write_wav_fixture("sc_e2e_music", 48_000, 0x3, 440.0, 0.5);
	let dialogue_wav = write_wav_fixture("sc_e2e_dialogue", 48_000, 0x3, 1_000.0, 0.25);

	// Track 0 = music (L only), Track 1 = dialogue (R only): reversed order!
	let (session, sequence, clip_music) =
		setup_audio_sequence("ExplicitSidechainE2E", &music_wav.0);
	let fps = session
		.snapshot()
		.sequences
		.first()
		.map(|s| s.frame_rate)
		.unwrap_or(Rational::new(25, 1));
	let one_sec_ticks = (fps.num as f64 / fps.den.max(1) as f64).round().max(1.0) as i64;
	let footage_dialogue = session
		.project()
		.import_footage(dialogue_wav.0.to_str().expect("utf-8 dialogue path"))
		.expect("import dialogue footage");
	let clip_dialogue = session
		.execute(EditCommand::PlaceFootageClip {
			footage: footage_dialogue,
			kind: TrackKind::Audio,
			track_index: 1,
			in_ts: 0,
			out_ts: one_sec_ticks,
			media_in_ts: 0,
		})
		.expect("place dialogue clip on track 1")
		.primary
		.expect("dialogue clip id");

	let audio_tracks: Vec<NodeId> = session
		.snapshot()
		.sequences
		.first()
		.expect("sequence")
		.tracks
		.iter()
		.filter(|t| t.kind == Some(TrackKind::Audio))
		.map(|t| t.id)
		.collect();
	assert!(audio_tracks.len() >= 2);
	let t_music = audio_tracks[0];
	let t_dialogue = audio_tracks[1];

	// Pan music hard-left and dialogue hard-right so each track is measured independently.
	assert!(session.set_clip_pan(clip_music, -1.0));
	assert!(session.set_clip_pan(clip_dialogue, 1.0));

	// Track 1 (dialogue) gets Volume(2.0) -> post-FX peak 0.5 (-6 dBFS), crossing -10 dBFS threshold.
	assert!(session.add_track_audio_effect(t_dialogue, AUDIO_VOLUME_ID, 0));
	assert!(session.set_track_audio_effect_param(t_dialogue, 0, "volume_in", 2.0));

	// Track 0 (music) gets Ducking targeting Track 1 explicitly.
	assert!(session.add_track_audio_effect(t_music, AUDIO_DUCKING_ID, 0));
	assert!(session.set_track_audio_effect_param(t_music, 0, "threshold_db", -10.0));
	assert!(session.set_track_audio_effect_param(t_music, 0, "amount_db", -12.0));
	assert!(session.set_track_audio_effect_param(t_music, 0, "attack_ms", 1.0));
	assert!(session.set_track_audio_effect_param(t_music, 0, "release_ms", 10.0));

	// Validation via Rust SDK: self-target and invalid target rejected.
	assert!(!session.set_track_audio_effect_sidechain_track(t_music, 0, Some(t_music)));
	assert!(!session.set_track_audio_effect_sidechain_track(t_music, 0, Some(NodeId::INVALID)));
	assert!(session.set_track_audio_effect_sidechain_track(t_music, 0, Some(t_dialogue)));
	assert_eq!(
		session.track_audio_effect_sidechain_track(t_music, 0),
		Some(t_dialogue)
	);
	let track_fx = session.track_audio_effects(t_music);
	assert_eq!(track_fx.len(), 1);
	assert_eq!(track_fx[0].sidechain_track, Some(t_dialogue));

	// 1. Preview & Export parity: Track 0 music (L) MUST be ducked by Track 1 dialogue (R)
	//    even though Track 0 precedes Track 1.
	let (s_start, s_end) = (12_000, 36_000);
	let preview = render_sequence_block(&session.project(), sequence, 48_000, 0x3);
	let export = export_and_decode_wav(
		&session.project(),
		sequence,
		"sidechain_e2e_parity",
		48_000,
		0x3,
	);
	let prev_l = channel_rms(&preview.samples(), 2, 0, s_start, s_end);
	let prev_r = channel_rms(&preview.samples(), 2, 1, s_start, s_end);
	let exp_l = channel_rms(&export.samples(), 2, 0, s_start, s_end);
	let exp_r = channel_rms(&export.samples(), 2, 1, s_start, s_end);
	// Unducked 0.5 sine RMS is ~0.3535; -12 dB ducked RMS is ~0.089.
	assert!(
		prev_l < 0.15,
		"Track 0 music L must duck against Track 1 post-FX dialogue, got RMS={prev_l}"
	);
	assert!(
		(prev_r - 0.3535).abs() < 0.03,
		"Track 1 boosted dialogue R must stay ~0.3535 RMS, got {prev_r}"
	);
	assert!(
		(prev_l - exp_l).abs() < 1e-3 && (prev_r - exp_r).abs() < 1e-3,
		"preview/export mismatch: preview=({prev_l}, {prev_r}) export=({exp_l}, {exp_r})"
	);

	// 2. Muting dialogue track degrades explicit target to Silent -> music returns to unducked (~0.3535 RMS).
	session
		.execute(EditCommand::SetTrackMuted {
			track: t_dialogue,
			muted: true,
		})
		.expect("mute dialogue");
	let muted_preview = render_sequence_block(&session.project(), sequence, 48_000, 0x3);
	let muted_l = channel_rms(&muted_preview.samples(), 2, 0, s_start, s_end);
	assert!(
		(muted_l - 0.3535).abs() < 0.03,
		"muting sidechain target must stop ducking (Silent, no fallback), got RMS={muted_l}"
	);
	session
		.execute(EditCommand::SetTrackMuted {
			track: t_dialogue,
			muted: false,
		})
		.expect("unmute dialogue");

	// 3. Save .ove and reopen: sidechain_track remaps and persists cleanly on both track and clip.
	assert!(session.add_clip_audio_effect(clip_music, AUDIO_DUCKING_ID, 0));
	assert!(session.set_clip_audio_effect_enabled(clip_music, 0, false));
	assert!(session.set_clip_audio_effect_sidechain_track(clip_music, 0, Some(t_dialogue)));
	assert_eq!(
		session.clip_audio_effect_sidechain_track(clip_music, 0),
		Some(t_dialogue)
	);
	assert_eq!(
		session.clip_audio(clip_music).expect("clip audio").effects[0].sidechain_track,
		Some(t_dialogue)
	);

	let ove_path = std::env::temp_dir()
		.join(format!("quercus_sidechain_e2e_{}.ove", std::process::id()))
		.to_string_lossy()
		.into_owned();
	session.save(&ove_path).expect("save project");
	let reopened = EditorSession::open(&ove_path).expect("reopen project");
	let _ = std::fs::remove_file(&ove_path);

	let reopened_seq = reopened
		.snapshot()
		.sequences
		.first()
		.expect("reopened seq")
		.id;
	let reopened_audio_tracks: Vec<NodeId> = reopened
		.snapshot()
		.sequences
		.first()
		.expect("reopened seq")
		.tracks
		.iter()
		.filter(|t| t.kind == Some(TrackKind::Audio))
		.map(|t| t.id)
		.collect();
	let rt_music = reopened_audio_tracks[0];
	let rt_dialogue = reopened_audio_tracks[1];
	assert_eq!(
		reopened.track_audio_effects(rt_music)[0].sidechain_track,
		Some(rt_dialogue)
	);
	let reopened_preview = render_sequence_block(&reopened.project(), reopened_seq, 48_000, 0x3);
	let reopened_l = channel_rms(&reopened_preview.samples(), 2, 0, s_start, s_end);
	assert!(
		reopened_l < 0.15,
		"reopened project must preserve explicit sidechain ducking, got L RMS={reopened_l}"
	);

	// 4. Delete dialogue track -> music renders safely unducked; Undo restores routing and ducking!
	session
		.execute(EditCommand::RemoveTrack { track: t_dialogue })
		.expect("remove dialogue track");
	let deleted_preview = render_sequence_block(&session.project(), sequence, 48_000, 0x3);
	let deleted_l = channel_rms(&deleted_preview.samples(), 2, 0, s_start, s_end);
	assert!(
		(deleted_l - 0.3535).abs() < 0.03,
		"deleted sidechain target must render safely unducked, got L RMS={deleted_l}"
	);
	assert!(quercus_engine_rs::node::undo());
	let restored_preview = render_sequence_block(&session.project(), sequence, 48_000, 0x3);
	let restored_l = channel_rms(&restored_preview.samples(), 2, 0, s_start, s_end);
	assert!(
		restored_l < 0.15,
		"undoing target track removal must automatically restore sidechain ducking, got L RMS={restored_l}"
	);
}

#[test]
fn explicit_sidechain_ducking_with_keyframed_source_track_e2e() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	let music_wav = write_wav_fixture("sc_kf_e2e_music", 48_000, 0x3, 440.0, 0.5);
	let dialogue_wav = write_wav_fixture("sc_kf_e2e_dialogue", 48_000, 0x3, 1_000.0, 0.5);

	// Reversed order: Track 0 = music (L), Track 1 = dialogue (R).
	let (session, sequence, clip_music) =
		setup_audio_sequence("SidechainKeyframedSourceE2E", &music_wav.0);
	let fps = session
		.snapshot()
		.sequences
		.first()
		.map(|s| s.frame_rate)
		.unwrap_or(Rational::new(25, 1));
	let one_sec_ticks = (fps.num as f64 / fps.den.max(1) as f64).round().max(1.0) as i64;
	let footage_dialogue = session
		.project()
		.import_footage(dialogue_wav.0.to_str().expect("utf-8 dialogue path"))
		.expect("import dialogue footage");
	let clip_dialogue = session
		.execute(EditCommand::PlaceFootageClip {
			footage: footage_dialogue,
			kind: TrackKind::Audio,
			track_index: 1,
			in_ts: 0,
			out_ts: one_sec_ticks,
			media_in_ts: 0,
		})
		.expect("place dialogue clip on track 1")
		.primary
		.expect("dialogue clip id");

	let audio_tracks: Vec<NodeId> = session
		.snapshot()
		.sequences
		.first()
		.expect("sequence")
		.tracks
		.iter()
		.filter(|t| t.kind == Some(TrackKind::Audio))
		.map(|t| t.id)
		.collect();
	let t_music = audio_tracks[0];
	let t_dialogue = audio_tracks[1];

	assert!(session.set_clip_pan(clip_music, -1.0));
	assert!(session.set_clip_pan(clip_dialogue, 1.0));

	// Keyframe dialogue base gain: silent (0.0) for [0.0s, 0.5s), full (1.0) from 0.5s onward.
	assert!(session.upsert_clip_audio_keyframe(
		clip_dialogue,
		None,
		"audio_gain",
		Rational::new(0, 1),
		0.0,
		KeyframeInterpolation::Hold,
		(0.0, 0.0),
		(0.0, 0.0),
	));
	assert!(session.upsert_clip_audio_keyframe(
		clip_dialogue,
		None,
		"audio_gain",
		Rational::new(1, 2),
		1.0,
		KeyframeInterpolation::Hold,
		(0.0, 0.0),
		(0.0, 0.0),
	));

	// Track 0 (music) ducks against Track 1 (dialogue) explicitly.
	assert!(session.add_track_audio_effect(t_music, AUDIO_DUCKING_ID, 0));
	assert!(session.set_track_audio_effect_param(t_music, 0, "threshold_db", -10.0));
	assert!(session.set_track_audio_effect_param(t_music, 0, "amount_db", -12.0));
	assert!(session.set_track_audio_effect_param(t_music, 0, "attack_ms", 1.0));
	assert!(session.set_track_audio_effect_param(t_music, 0, "release_ms", 10.0));
	assert!(session.set_track_audio_effect_sidechain_track(t_music, 0, Some(t_dialogue)));

	let preview = render_sequence_block(&session.project(), sequence, 48_000, 0x3);
	let export = export_and_decode_wav(
		&session.project(),
		sequence,
		"sidechain_kf_e2e_parity",
		48_000,
		0x3,
	);

	// Early window [0.1s, 0.4s]: dialogue is keyframed to 0.0 -> music stays unducked (~0.3535).
	let early_l = channel_rms(&preview.samples(), 2, 0, 4_800, 19_200);
	let early_r = channel_rms(&preview.samples(), 2, 1, 4_800, 19_200);
	assert!(
		(early_l - 0.3535).abs() < 0.03,
		"early music L must stay unducked while keyframed dialogue is 0.0, got RMS={early_l}"
	);
	assert!(
		early_r < 1e-4,
		"early dialogue R must be keyframed silent, got RMS={early_r}"
	);

	// Late window [0.6s, 0.9s]: dialogue jumps to 1.0 -> Track 0 music ducks (< 0.15).
	let late_l = channel_rms(&preview.samples(), 2, 0, 28_800, 43_200);
	let late_r = channel_rms(&preview.samples(), 2, 1, 28_800, 43_200);
	let exp_early_l = channel_rms(&export.samples(), 2, 0, 4_800, 19_200);
	let exp_late_l = channel_rms(&export.samples(), 2, 0, 28_800, 43_200);
	assert!(
		late_l < 0.15,
		"late music L must duck once keyframed Track 1 dialogue turns on, got RMS={late_l}"
	);
	assert!(
		(late_r - 0.3535).abs() < 0.03,
		"late dialogue R must reach ~0.3535 RMS, got RMS={late_r}"
	);
	assert!(
		(early_l - exp_early_l).abs() < 1e-3 && (late_l - exp_late_l).abs() < 1e-3,
		"preview/export parity mismatch: early=({early_l},{exp_early_l}) late=({late_l},{exp_late_l})"
	);

	// Save .ove and reopen: both keyframe curve and sidechain_track survive round-trip.
	let ove_path = std::env::temp_dir()
		.join(format!(
			"quercus_sidechain_kf_e2e_{}.ove",
			std::process::id()
		))
		.to_string_lossy()
		.into_owned();
	assert!(session.project().save(Some(&ove_path)));
	let reopened = EditorSession::open(&ove_path).expect("reopen .ove");
	let _ = std::fs::remove_file(&ove_path);
	let reopened_seq = reopened
		.snapshot()
		.sequences
		.first()
		.expect("reopened seq")
		.id;
	let reopened_preview = render_sequence_block(&reopened.project(), reopened_seq, 48_000, 0x3);
	let r_early_l = channel_rms(&reopened_preview.samples(), 2, 0, 4_800, 19_200);
	let r_late_l = channel_rms(&reopened_preview.samples(), 2, 0, 28_800, 43_200);
	assert!(
		(r_early_l - early_l).abs() < 1e-3 && (r_late_l - late_l).abs() < 1e-3,
		"reopened project mismatch: early=({r_early_l},{early_l}) late=({r_late_l},{late_l})"
	);
}

fn write_multichannel_wav_fixture(
	tag: &str,
	sample_rate: i32,
	channel_layout: u64,
	channel_tones: &[(f32, f32)],
) -> TempFile {
	let file = temp_path(tag, "wav");
	let channels = channel_layout.count_ones() as usize;
	assert_eq!(channels, channel_tones.len());
	let mut params = CodecParams::new();
	params
		.set_filename(file.0.to_str().expect("utf-8 temp path"))
		.expect("set wav filename");
	params.format = Format::WAV as i32;
	params.audio_enabled = 1;
	params.audio_codec = Codec::PCM as i32;
	params.audio_sample_rate = sample_rate;
	params.audio_channel_layout = channel_layout;
	params.audio_sample_format = SampleFormat::F32 as i32;

	let session = EncoderSession::create(&params).expect("create multichannel wav encoder");
	session.open().expect("open multichannel wav encoder");
	let mut samples = Vec::with_capacity(sample_rate as usize * channels);
	for frame in 0..sample_rate as usize {
		for &(freq_hz, amp) in channel_tones {
			let v = if amp == 0.0 {
				0.0
			} else {
				(frame as f32 * freq_hz * TAU / sample_rate as f32).sin() * amp
			};
			samples.push(v);
		}
	}
	session
		.write_audio(&samples, sample_rate)
		.expect("write multichannel wav samples");
	session.flush().expect("flush multichannel wav encoder");
	session.close().expect("close multichannel wav encoder");
	file
}

fn render_preview_block_one_sec(session: &EditorSession, sequence: NodeId) -> AudioBlock {
	let preview_session = EditorSession::from_project(session.project()).expect("preview session");
	let mut program =
		PreviewSession::program(preview_session, sequence, (16, 16)).expect("program preview");
	program
		.seek(Rational::new(0, 1))
		.expect("seek preview to 0");
	let preview_req = program.request_audio(1.0).expect("request preview audio");
	assert!(preview_req.wait(), "preview audio wait");
	preview_req.take().expect("take preview").block
}

#[test]
fn multichannel_51_preview_render_export_and_channel_isolation() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	// Distinct frequency and amplitude per channel: FL, FR, FC, LFE, Ls, Rs.
	let tones: [(f32, f32); 6] = [
		(220.0, 0.60),
		(330.0, 0.50),
		(440.0, 0.40),
		(80.0, 0.30),
		(550.0, 0.20),
		(660.0, 0.10),
	];

	for (tag, layout) in [
		("51_side", CHANNEL_LAYOUT_5POINT1),
		("51_back", CHANNEL_LAYOUT_5POINT1_BACK),
	] {
		let src = write_multichannel_wav_fixture(tag, 48_000, layout, &tones);
		let (session, sequence, _clip) = setup_audio_sequence(tag, &src.0);
		assert!(
			session
				.project()
				.sequence_set_audio_params(sequence, 48_000, layout)
		);
		let seq_params = session
			.project()
			.sequence_audio_params(sequence)
			.expect("sequence audio params");
		assert_eq!(seq_params.sample_rate, 48_000);
		assert_eq!(seq_params.channel_layout, layout);

		// 1. PreviewSession::program respects the sequence's 5.1 layout (not stereo).
		let preview_block = render_preview_block_one_sec(&session, sequence);
		let info = preview_block.info();
		assert_eq!(info.sample_rate, 48_000);
		assert_eq!(info.channel_layout, layout);
		assert_eq!(info.channel_count, 6);
		assert_eq!(preview_block.frame_count(), 48_000);

		let preview_samples = preview_block.samples();
		assert_all_finite(&preview_samples, tag);
		let levels = preview_block.levels();
		assert_eq!(levels.channels.len(), 6);
		assert!(!levels.silence);

		let (ss, se) = frame_range(48_000, 0.1, 0.9);
		for (ch, &(_freq, amp)) in tones.iter().enumerate() {
			let expected_rms = amp / 2.0f32.sqrt();
			let got_rms = channel_rms(&preview_samples, 6, ch, ss, se);
			let got_peak = levels.channels[ch].peak_linear as f32;
			assert!(
				(got_rms - expected_rms).abs() < 0.015,
				"{tag} ch{ch}: rms {got_rms:.4} != expected {expected_rms:.4}"
			);
			assert!(
				(got_peak - amp).abs() < 0.02,
				"{tag} ch{ch}: level peak {got_peak:.4} != expected {amp:.4}"
			);
		}

		// 2. Preview matches task::render_audio and WAV export (both explicit and inherited 0 layout).
		let rendered = render_sequence_block(&session.project(), sequence, 48_000, layout);
		let render_samples = rendered.samples();
		assert!(
			max_abs_diff(&preview_samples, &render_samples) < 1e-6,
			"{tag}: preview and render_audio diverged"
		);

		let explicit_wav = export_and_decode_wav(
			&session.project(),
			sequence,
			&format!("{tag}_exp"),
			48_000,
			layout,
		);
		assert_eq!(explicit_wav.info().channel_count, 6);
		assert!(
			max_abs_diff(&render_samples, &explicit_wav.samples()) < 1e-3,
			"{tag}: explicit 5.1 WAV export diverged from render_audio"
		);

		// Inherited export (audio_sample_rate = 0, audio_channel_layout = 0) must use sequence 5.1.
		let inherited_wav = temp_path(&format!("{tag}_inh"), "wav");
		export_audio_only(
			&session.project(),
			sequence,
			&inherited_wav.0,
			Format::WAV,
			Codec::PCM,
			0,
			0,
			0,
		);
		let decoded_inherited = decode_audio_file(&inherited_wav.0, 48_000, layout);
		assert_eq!(decoded_inherited.info().channel_count, 6);
		assert_eq!(decoded_inherited.frame_count(), 48_000);
		assert!(
			max_abs_diff(&render_samples, &decoded_inherited.samples()) < 1e-3,
			"{tag}: inherited 5.1 WAV export diverged from render_audio"
		);

		// 3. Save .ove and reopen: sequence 5.1 audio params survive round-trip.
		let (_ove, reopened, reopened_seq, _reopened_clip) =
			save_and_reopen_sequence_and_clip(session, &format!("{tag}_ove"), tag);
		let reopened_params = reopened
			.project()
			.sequence_audio_params(reopened_seq)
			.expect("reopened sequence audio params");
		assert_eq!(reopened_params.sample_rate, 48_000);
		assert_eq!(reopened_params.channel_layout, layout);
		let reopened_preview = render_preview_block_one_sec(&reopened, reopened_seq);
		assert_eq!(reopened_preview.info().channel_count, 6);
		assert_eq!(reopened_preview.info().channel_layout, layout);
		assert!(
			max_abs_diff(&preview_samples, &reopened_preview.samples()) < 1e-6,
			"{tag}: reopened 5.1 preview diverged"
		);
	}

	// 4. 5.1 -> stereo downmix and stereo -> 5.1 upmix produce finite, audible audio.
	let src_51 = write_multichannel_wav_fixture("dm_51", 48_000, CHANNEL_LAYOUT_5POINT1, &tones);
	let (s_dm, seq_dm, _) = setup_audio_sequence("Downmix51", &src_51.0);
	let downmixed = render_sequence_block(&s_dm.project(), seq_dm, 48_000, CHANNEL_LAYOUT_STEREO);
	assert_eq!(downmixed.info().channel_count, 2);
	assert_eq!(downmixed.frame_count(), 48_000);
	assert_all_finite(&downmixed.samples(), "5.1->stereo");
	assert!(!downmixed.levels().silence);

	let src_st = write_wav_fixture("um_st", 48_000, CHANNEL_LAYOUT_STEREO, 440.0, 0.5);
	let (s_um, seq_um, _) = setup_audio_sequence("Upmix51", &src_st.0);
	assert!(
		s_um.project()
			.sequence_set_audio_params(seq_um, 48_000, CHANNEL_LAYOUT_5POINT1)
	);
	let upmixed = render_preview_block_one_sec(&s_um, seq_um);
	assert_eq!(upmixed.info().channel_count, 6);
	assert_eq!(upmixed.info().channel_layout, CHANNEL_LAYOUT_5POINT1);
	assert_eq!(upmixed.frame_count(), 48_000);
	assert_all_finite(&upmixed.samples(), "stereo->5.1");
	assert!(!upmixed.levels().silence);

	// 5. Runtime-probed optional 5.1 AAC/M4A export check (skips gracefully if codec lacks 5.1).
	let probe_m4a = temp_path("51_aac_probe", "m4a");
	let mut probe = CodecParams::new();
	probe
		.set_filename(probe_m4a.0.to_str().expect("utf-8 probe path"))
		.expect("probe filename");
	probe.format = Format::MPEG4Audio as i32;
	probe.audio_enabled = 1;
	probe.audio_codec = Codec::AAC as i32;
	probe.audio_sample_rate = 48_000;
	probe.audio_channel_layout = CHANNEL_LAYOUT_5POINT1;
	probe.audio_bit_rate = 384_000;
	let aac_51_supported = EncoderSession::create(&probe)
		.and_then(|enc| {
			let ok = enc.open().is_ok();
			let _ = enc.close();
			ok.then_some(true)
		})
		.unwrap_or(false);
	if aac_51_supported {
		let m4a = temp_path("51_aac_out", "m4a");
		export_audio_only(
			&s_dm.project(),
			seq_dm,
			&m4a.0,
			Format::MPEG4Audio,
			Codec::AAC,
			48_000,
			CHANNEL_LAYOUT_5POINT1,
			384_000,
		);
		let decoded_m4a = decode_audio_file(&m4a.0, 48_000, CHANNEL_LAYOUT_5POINT1);
		assert_eq!(decoded_m4a.info().channel_count, 6);
		assert_eq!(decoded_m4a.frame_count(), 48_000);
		assert_all_finite(&decoded_m4a.samples(), "5.1 AAC decode");
		assert!(!decoded_m4a.levels().silence);
	}
}

#[test]
fn multichannel_51_effects_loudness_and_normalize() {
	let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
	init_render();

	// 1. Clip Pan + built-in DSP chain (EQ, Compressor, Limiter, Gate) on 5.1.
	let tones: [(f32, f32); 6] = [
		(440.0, 0.50),
		(440.0, 0.50),
		(440.0, 0.40),
		(80.0, 0.35),
		(440.0, 0.30),
		(440.0, 0.25),
	];
	let src = write_multichannel_wav_fixture("fx_51", 48_000, CHANNEL_LAYOUT_5POINT1, &tones);
	let (session, sequence, clip) = setup_audio_sequence("Effects51", &src.0);
	assert!(
		session
			.project()
			.sequence_set_audio_params(sequence, 48_000, CHANNEL_LAYOUT_5POINT1)
	);

	// Base clip pan hard right: silences FL (ch 0), preserves FR (ch 1) and FC/LFE/Ls/Rs (ch 2..5).
	assert!(session.set_clip_pan(clip, 1.0));
	let panned = render_preview_block_one_sec(&session, sequence);
	let panned_samples = panned.samples();
	let (ss, se) = frame_range(48_000, 0.1, 0.9);
	assert!(channel_peak(&panned_samples, 6, 0, ss, se) < 1e-3);
	for (ch, &(_f, amp)) in tones.iter().enumerate().skip(1) {
		let rms = channel_rms(&panned_samples, 6, ch, ss, se);
		let expected = amp / 2.0f32.sqrt();
		assert!(
			(rms - expected).abs() < 0.02,
			"pan ch{ch}: rms {rms:.4} != {expected:.4}"
		);
	}

	// Reset clip pan and exercise Pan effect, keyframed Pan, EQ, Compressor, Gate, and Limiter on 5.1.
	assert!(session.set_clip_pan(clip, 0.0));
	assert!(session.add_clip_audio_effect(clip, AUDIO_PAN_ID, 0));
	assert!(session.set_clip_audio_effect_param(clip, 0, "panning_in", -1.0));
	let fx_panned = render_preview_block_one_sec(&session, sequence).samples();
	assert!(channel_peak(&fx_panned, 6, 1, ss, se) < 1e-3);
	assert!(channel_rms(&fx_panned, 6, 0, ss, se) > 0.3);
	assert!(channel_rms(&fx_panned, 6, 2, ss, se) > 0.2);
	assert!(channel_rms(&fx_panned, 6, 4, ss, se) > 0.15);

	// Keyframed Pan effect (hard left -> hard right) must preserve surround channels 2..5.
	assert!(session.upsert_clip_audio_keyframe(
		clip,
		Some(0),
		"panning_in",
		Rational::new(0, 1),
		-1.0,
		KeyframeInterpolation::Hold,
		(0.0, 0.0),
		(0.0, 0.0),
	));
	assert!(session.upsert_clip_audio_keyframe(
		clip,
		Some(0),
		"panning_in",
		Rational::new(1, 2),
		1.0,
		KeyframeInterpolation::Hold,
		(0.0, 0.0),
		(0.0, 0.0),
	));
	let kf_panned = render_preview_block_one_sec(&session, sequence).samples();
	let (es, ee) = frame_range(48_000, 0.1, 0.4);
	let (ls, le) = frame_range(48_000, 0.6, 0.9);
	assert!(channel_peak(&kf_panned, 6, 1, es, ee) < 1e-3);
	assert!(channel_peak(&kf_panned, 6, 0, ls, le) < 1e-3);
	assert!(channel_rms(&kf_panned, 6, 4, es, ee) > 0.15);
	assert!(channel_rms(&kf_panned, 6, 4, ls, le) > 0.15);

	// Stack EQ + Compressor + Gate + Master-bus Limiter on 5.1.
	assert!(session.remove_clip_audio_effect(clip, 0));
	assert!(session.add_clip_audio_effect(clip, AUDIO_EQ_ID, 0));
	assert!(session.set_clip_audio_effect_param(clip, 0, "low_gain_db", 2.0));
	assert!(session.add_clip_audio_effect(clip, AUDIO_COMPRESSOR_ID, 1));
	assert!(session.add_clip_audio_effect(clip, AUDIO_GATE_ID, 2));
	assert!(session.add_audio_bus_effect(AUDIO_LIMITER_ID, 0));
	assert!(session.set_audio_bus_effect_param(0, "ceiling_db", -12.0));
	let limited = render_preview_block_one_sec(&session, sequence).samples();
	assert_all_finite(&limited, "5.1 full DSP chain");
	let ceiling = 10f32.powf(-12.0 / 20.0);
	for ch in 0..6 {
		let peak = channel_peak(&limited, 6, ch, 0, 48_000);
		assert!(
			peak <= ceiling + 0.01,
			"5.1 limiter ch{ch} peak {peak:.4} exceeded ceiling {ceiling:.4}"
		);
	}

	// 2. Loudness on LFE-only 5.1 clip: LFE is excluded from BS.1770 LUFS, still metered by peak.
	let lfe_only = write_multichannel_wav_fixture(
		"lfe_only_51",
		48_000,
		CHANNEL_LAYOUT_5POINT1,
		&[
			(0.0, 0.0),
			(0.0, 0.0),
			(0.0, 0.0),
			(80.0, 0.5),
			(0.0, 0.0),
			(0.0, 0.0),
		],
	);
	let (s_lfe, seq_lfe, _) = setup_audio_sequence("LfeOnly51", &lfe_only.0);
	assert!(
		s_lfe
			.project()
			.sequence_set_audio_params(seq_lfe, 48_000, CHANNEL_LAYOUT_5POINT1)
	);
	let lfe_loudness = s_lfe
		.measure_loudness(one_sec())
		.expect("measure LFE-only 5.1 loudness");
	assert_eq!(lfe_loudness.integrated_lufs, f64::NEG_INFINITY);
	assert!(lfe_loudness.peak_dbfs.is_finite() && lfe_loudness.peak_dbfs > -10.0);
	assert_eq!(s_lfe.normalize_loudness(one_sec(), -14.0, Some(-1.0)), None);

	// 3. Loudness normalization on a quiet 5.1 mix converges to -14 LUFS with true-peak guard.
	let quiet_51 = write_multichannel_wav_fixture(
		"quiet_51",
		48_000,
		CHANNEL_LAYOUT_5POINT1,
		&[
			(1_000.0, 0.05),
			(1_000.0, 0.05),
			(1_000.0, 0.04),
			(80.0, 0.08),
			(1_000.0, 0.03),
			(1_000.0, 0.03),
		],
	);
	let (s_norm, seq_norm, _) = setup_audio_sequence("Norm51", &quiet_51.0);
	assert!(
		s_norm
			.project()
			.sequence_set_audio_params(seq_norm, 48_000, CHANNEL_LAYOUT_5POINT1)
	);
	let before = s_norm.measure_loudness(one_sec()).expect("before 5.1");
	assert!(before.integrated_lufs < -18.0);
	let norm = s_norm
		.normalize_loudness(one_sec(), -14.0, Some(-1.0))
		.expect("normalize 5.1");
	assert!(norm.applied);
	let after = s_norm.measure_loudness(one_sec()).expect("after 5.1");
	assert!(
		(after.integrated_lufs - (-14.0)).abs() < 0.3,
		"normalized 5.1 LUFS {:.2} != -14.0",
		after.integrated_lufs
	);
	assert!(after.peak_dbfs <= -0.95);
}
