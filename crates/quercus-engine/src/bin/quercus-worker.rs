fn main() {
	let args = std::env::args().collect::<Vec<_>>();
	if args.iter().any(|arg| arg == "--ofx-host") {
		std::process::exit(quercus_engine::worker::ofx_host::ofx_host_main(&args));
	}
	let backend = args
		.iter()
		.position(|arg| arg == "--backend")
		.and_then(|index| args.get(index + 1))
		.map(String::as_str)
		.or_else(|| {
			args.get(1)
				.map(String::as_str)
				.filter(|arg| !arg.starts_with("--"))
		})
		.unwrap_or("cpu");
	std::process::exit(quercus_engine::worker::worker_main(backend));
}
