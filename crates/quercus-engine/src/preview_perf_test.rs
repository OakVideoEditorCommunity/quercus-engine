// Quercus Video Editor - Non-Linear Video Editor
// Copyright (C) 2026 Quercus Team
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

use crate::coretypes::QuercusRational;
use crate::editor_commands::{
	create_project, create_sequence_with_params, import_footage, place_footage_clip,
};
use crate::node::{
	ProjectHandle, quercus_node_id_is_valid, quercus_project_release,
	quercus_sequence_track_list_at,
};
use crate::render::{
	QUERCUS_RENDER_BACKEND_PIPELINE, quercus_render_manager_init,
	quercus_render_manager_is_initialized, quercus_render_manager_shutdown,
};
use crate::timeline::quercus_timeline_add_track;
use quercus_core::Rational;
use quercus_node::track::TrackType;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

const WIDTH: i32 = 3840;
const HEIGHT: i32 = 2160;
const FPS: i64 = 30;

struct PreviewFixture {
	project: *mut ProjectHandle,
	media_dir: PathBuf,
}

impl Drop for PreviewFixture {
	fn drop(&mut self) {
		unsafe { quercus_project_release(self.project) };
		quercus_render_manager_shutdown();
		if env::var_os("QUERCUS_PREVIEW_PERF_KEEP").is_none() {
			let _ = fs::remove_dir_all(&self.media_dir);
		}
	}
}

fn four_track_project() -> (PreviewFixture, u64) {
	let media_dir = env::temp_dir().join(format!("quercus-preview-4k-perf-{}", std::process::id()));
	fs::create_dir_all(&media_dir).expect("create performance media directory");
	let project = create_project();
	let sequence = create_sequence_with_params(
		&project,
		"Four-track 4K color bars",
		Some((WIDTH, HEIGHT, Rational::new(FPS, 1), false)),
	);
	let project_handle = ProjectHandle::from_arc(project.clone());
	let track_list =
		unsafe { quercus_sequence_track_list_at(project_handle, sequence.identity(), 0) };

	for track in 0..4_usize {
		if track > 0 {
			assert!(quercus_node_id_is_valid(unsafe {
				quercus_timeline_add_track(project_handle, track_list)
			}));
		}
		let path = media_dir.join(format!("bars-{track}.mp4"));
		let source = format!(
			"testsrc2=size={WIDTH}x{HEIGHT}:rate={FPS},hue=h={}",
			track * 45
		);
		let status = Command::new("ffmpeg")
			.args([
				"-hide_banner",
				"-loglevel",
				"error",
				"-nostdin",
				"-y",
				"-f",
				"lavfi",
				"-i",
				&source,
				"-frames:v",
				"60",
				"-c:v",
				"libx264",
				"-preset",
				"ultrafast",
				"-crf",
				"18",
				"-pix_fmt",
				"yuv420p",
			])
			.arg(&path)
			.status()
			.expect("run ffmpeg for a 4K color-bar track");
		assert!(status.success(), "failed to generate {path:?}");
		let footage = import_footage(&project, &path).expect("import generated 4K footage");
		place_footage_clip(
			&project,
			sequence,
			footage,
			TrackType::Video,
			track,
			0,
			60,
			0,
		)
		.expect("place generated 4K footage");
	}

	(
		PreviewFixture {
			project: project_handle,
			media_dir,
		},
		sequence.identity(),
	)
}

fn render_preview(
	project: *mut ProjectHandle,
	sequence: u64,
	frame: u64,
	pixels: &mut [f32],
) -> bool {
	unsafe {
		let task = crate::task::quercus_task_video_render_playback(
			project,
			sequence,
			QuercusRational {
				num: frame as i64,
				den: FPS,
			},
			WIDTH,
			HEIGHT,
			0,
			frame as i64,
			0,
			1,
			false,
			false,
		);
		if task == 0 || !crate::task::quercus_task_wait(task) {
			crate::task::quercus_task_release(task);
			return false;
		}
		let video = crate::task::quercus_task_take_video(task);
		let mut info = crate::preview_video::QuercusVideoBufferInfo::default();
		let valid = !video.is_null()
			&& crate::preview_video::quercus_video_buffer_info(video, &mut info)
			&& info.width == WIDTH
			&& info.height == HEIGHT
			&& info.byte_count == pixels.len() * std::mem::size_of::<f32>();
		let copied = valid.then(|| {
			crate::preview_video::quercus_video_buffer_copy_bytes(
				video,
				pixels.as_mut_ptr().cast(),
				info.byte_count,
			)
		});
		if !video.is_null() {
			crate::preview_video::quercus_video_buffer_release(video);
		}
		crate::task::quercus_task_release(task);
		copied == Some(pixels.len() * std::mem::size_of::<f32>())
	}
}

#[test]
#[ignore = "4K four-track performance measurement; run explicitly with --ignored --nocapture"]
fn preview_f32_four_tracks_4k_color_bars_perf() {
	let frames = env::var("QUERCUS_PREVIEW_PERF_FRAMES")
		.ok()
		.and_then(|value| value.parse::<u64>().ok())
		.unwrap_or(60);
	let (_fixture, sequence) = four_track_project();
	if !quercus_render_manager_is_initialized() {
		assert!(quercus_render_manager_init(QUERCUS_RENDER_BACKEND_PIPELINE));
	}

	let mut pixels = vec![0.0_f32; (WIDTH * HEIGHT * 4) as usize];
	for _ in 0..2 {
		assert!(
			render_preview(_fixture.project, sequence, 0, &mut pixels),
			"preview warm-up failed"
		);
	}

	let started = Instant::now();
	let mut samples = Vec::with_capacity(frames as usize);
	for frame in 0..frames {
		let before = Instant::now();
		assert!(
			render_preview(_fixture.project, sequence, frame, &mut pixels),
			"preview failed at frame {frame}"
		);
		samples.push(before.elapsed().as_secs_f64() * 1000.0);
	}
	let elapsed = started.elapsed().as_secs_f64();
	let fps = frames as f64 / elapsed;
	samples.sort_by(|a, b| a.total_cmp(b));
	let mean = samples.iter().sum::<f64>() / frames as f64;
	let p50 = samples[frames as usize / 2];
	let p95 = samples[((frames as f64 * 0.95).ceil() as usize - 1).max(0)];
	let max = samples[frames as usize - 1];
	eprintln!(
		"[preview-perf] tracks=4 size={WIDTH}x{HEIGHT} frames={frames} wall_ms={:.2} fps={fps:.2} mean_ms={mean:.2} p50_ms={p50:.2} p95_ms={p95:.2} max_ms={max:.2}",
		elapsed * 1000.0,
	);

	for pixel in pixels.chunks_exact(4) {
		assert!(
			pixel.iter().all(|value| value.is_finite()),
			"non-finite preview sample"
		);
		assert!(pixel[3] > 0.99, "unexpected transparent preview pixel");
	}
	let mut darkest = f32::INFINITY;
	let mut brightest = f32::NEG_INFINITY;
	for channel in pixels.chunks_exact(4).flat_map(|pixel| &pixel[..3]) {
		darkest = darkest.min(*channel);
		brightest = brightest.max(*channel);
	}
	assert!(brightest > darkest, "color bars produced a flat preview");

	if let Some(minimum) = env::var("QUERCUS_PREVIEW_PERF_MIN_FPS")
		.ok()
		.and_then(|value| value.parse::<f64>().ok())
	{
		assert!(
			fps >= minimum,
			"throughput regression: {fps:.2} fps < {minimum:.2} fps"
		);
	}
}
