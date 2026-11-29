fn main() {
    let args: Vec<String> = std::env::args().collect();
    onehundo_client::daemon_main::run(&args);
}
