fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
    if wispd::capture_worker_args(&words)? {
        return wispd::start_capture_worker();
    }
    if let Some((dir, lib)) = wispd::stt_worker_args(&words)? {
        return wispd::run_stt_worker(dir, lib);
    }
    if let Some(doctor) = wispd::atspi_worker_args(&words)? {
        return wispd::start_atspi_worker(doctor);
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(wispd::run_daemon())
}
