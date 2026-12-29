//! Monitor the process independently of both output pipes. FFmpeg may stop
//! reporting progress while blocked on input or during encoder initialization.

use super::*;
use quercus_core::cancelatom::CancelAtom;
use std::io::{Read, Result as IoResult};
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(40);

/// Every monitored child leads its own Unix process group. A configured
/// wrapper may wait for another process that inherits both output pipes.
pub(super) fn spawn(command: &mut Command) -> IoResult<Child> {
	#[cfg(unix)]
	{
		use std::os::unix::process::CommandExt;
		command.process_group(0);
	}
	command.stdin(Stdio::null()).spawn()
}

fn stop(child: &mut Child) {
	#[cfg(unix)]
	if let Ok(id) = libc::pid_t::try_from(child.id()) {
		if id > 1 {
			// SAFETY: the unreaped child was started by spawn with PGID = PID.
			unsafe {
				libc::killpg(id, libc::SIGKILL);
			}
		}
	}
	let _ = child.kill();
	let _ = child.wait();
}

fn monitor(
	child: &mut Child,
	cancel: Option<&CancelAtom>,
	limit: Option<Duration>,
	mut tick: impl FnMut(),
) -> IoResult<ExitStatus> {
	let start = Instant::now();
	loop {
		if cancel.is_some_and(CancelAtom::is_cancelled)
			|| limit.is_some_and(|d| start.elapsed() >= d)
		{
			stop(child);
			return Err(std::io::ErrorKind::Interrupted.into());
		}
		tick();
		match child.try_wait() {
			Ok(Some(exit)) => return Ok(exit),
			Ok(None) => thread::sleep(POLL),
			Err(error) => {
				let _ = child.kill();
				let _ = child.wait();
				return Err(error);
			}
		}
	}
}

/// Encoder listings and duration probes have bounded output and run time.
pub(super) fn probe(command: &mut Command, cancel: Option<&CancelAtom>) -> IoResult<Vec<u8>> {
	if cancel.is_some_and(CancelAtom::is_cancelled) {
		return Err(std::io::ErrorKind::Interrupted.into());
	}
	let mut child = spawn(command.stdout(Stdio::piped()).stderr(Stdio::null()))?;
	let stdout = child.stdout.take().unwrap();
	let (send, recv) = sync::mpsc::channel();
	thread::spawn(move || {
		let mut data = Vec::new();
		let result = stdout.take(1024 * 1024).read_to_end(&mut data);
		let _ = send.send(result.map(|_| data));
	});
	let status = monitor(&mut child, cancel, Some(Duration::from_secs(10)), || {})?;
	if !status.success() {
		return Err(std::io::Error::other("probe failed"));
	}
	recv.recv_timeout(Duration::from_secs(1))
		.map_err(|_| std::io::ErrorKind::TimedOut)?
}

/// Deliver only new progress while keeping cancellation independent of output.
pub(super) fn transcode(child: &mut Child, task: &mut Task, duration: f64) -> IoResult<ExitStatus> {
	let latest = sync::Arc::new(sync::Mutex::new(0.0));
	if let Some(stdout) = child.stdout.take() {
		let progress = latest.clone();
		thread::spawn(move || {
			for line in BufReader::new(stdout).lines().map_while(|line| line.ok()) {
				if let Some(p) = ProxyTask::parse_progress(&line, duration) {
					*progress.lock().unwrap_or_else(|e| e.into_inner()) = p;
				}
			}
		});
	}
	let cancel = task.cancel_atom.clone();
	let mut last = 0.0;
	monitor(child, Some(&cancel), None, || {
		let p = *latest.lock().unwrap_or_else(|e| e.into_inner());
		if p - last > 0.001 {
			last = p;
			task.emit_progress(p);
		}
	})
}

#[cfg(all(test, unix))]
mod tests {
	use super::*;

	#[test]
	fn silent_child_is_reaped_on_cancel_with_or_without_stdout() {
		for output in [Stdio::piped(), Stdio::null()] {
			let mut child = spawn(Command::new("sleep").arg("5").stdout(output)).unwrap();
			let mut task = Task::new("silent", None);
			let flag = task.cancel_atom.clone();
			let signal = thread::spawn(move || {
				thread::sleep(POLL);
				flag.cancel();
			});
			let start = Instant::now();
			assert!(transcode(&mut child, &mut task, 1.0).is_err());
			signal.join().unwrap();
			assert!(start.elapsed() < Duration::from_secs(2));
			assert!(child.try_wait().unwrap().is_some());
		}
	}

	#[test]
	fn timing_out_a_wrapper_closes_descendant_pipes() {
		let mut child = spawn(
			Command::new("sh")
				.args(["-c", "sleep 5 & echo started; wait"])
				.stdout(Stdio::piped()),
		)
		.unwrap();
		let mut output = BufReader::new(child.stdout.take().unwrap());
		let mut line = String::new();
		output.read_line(&mut line).unwrap();
		assert_eq!(line, "started\n");
		assert!(monitor(&mut child, None, Some(POLL), || {}).is_err());
		let (tx, rx) = sync::mpsc::channel();
		thread::spawn(move || {
			let _ = tx.send(output.read_line(&mut line).unwrap());
		});
		assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), 0);
	}

	#[test]
	fn bounded_probes_capture_output_and_reap_timeouts() {
		assert_eq!(
			probe(Command::new("printf").arg("12"), None).unwrap(),
			b"12"
		);
		assert!(probe(&mut Command::new("false"), None).is_err());
		let mut child = spawn(Command::new("sleep").arg("5")).unwrap();
		assert!(monitor(&mut child, None, Some(POLL), || {}).is_err());
		assert!(child.try_wait().unwrap().is_some());
	}
}
