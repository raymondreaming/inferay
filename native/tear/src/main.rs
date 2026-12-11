mod dock;
mod queue;
mod workspace;

fn main() {
    if let Err(error) = tear_host::serve_tests(vec![
        Box::new(dock::DockTest),
        Box::new(queue::QueueTest),
        Box::new(workspace::WorkspaceTest),
    ]) {
        eprintln!("inferay-tear: {error}");
        std::process::exit(1);
    }
}
