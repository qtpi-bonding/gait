fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.first().map(String::as_str) == Some("__run-tool") {
        // The spine re-execs the brain binary for tools, so this mock must dispatch the hand role.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to start the tokio runtime");
        runtime.block_on(gait_core::__dispatch_role(&argv));
        return;
    }
    gait_testkit::mock_brain::run();
}
