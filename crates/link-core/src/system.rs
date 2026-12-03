//! The host interface every backend reads and changes the machine through, so backend logic is
//! tested against captured output and never touches a real host.

/// Everything a backend needs from the host it runs on.
pub trait System {
    /// Reads a file, or `None` when it does not exist.
    fn read(&self, path: &str) -> Option<String>;
    fn write(&mut self, path: &str, contents: &str) -> Result<(), String>;
    /// Runs a command and returns its standard output.
    fn run(&mut self, argv: &[&str]) -> Result<String, String>;
}
