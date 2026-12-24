// Process assertions shared by subprocess tests.

fn assert_process_stopped(pid: &str) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let output = std::process::Command::new("ps").args(["-p", pid, "-o", "stat="]).output().unwrap();
        let state = String::from_utf8_lossy(&output.stdout);
        if state.trim().is_empty() || state.trim_start().starts_with('Z') { return; }
        assert!(std::time::Instant::now() < end, "query helper {pid} is still running");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
