use golem_rust::{agent_definition, agent_implementation};
use std::fs::{File, create_dir_all, write};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

#[agent_definition(serial = true)]
pub trait Inspection {
    fn new(name: String, path: String, contents: Vec<u8>, fail: bool) -> Self;
    fn replace(&self, path: String, contents: Vec<u8>, delay_ms: u64);
    fn write_in_parts(&self, path: String, first: Vec<u8>, second: Vec<u8>, delay_ms: u64);
}

struct InspectionImpl;

#[agent_implementation]
impl Inspection for InspectionImpl {
    fn new(_name: String, path: String, contents: Vec<u8>, fail: bool) -> Self {
        assert!(!fail, "inspection initializer failed");
        create_dir_all(Path::new(&path).parent().unwrap()).unwrap();
        write(path, contents).unwrap();
        Self
    }

    fn replace(&self, path: String, contents: Vec<u8>, delay_ms: u64) {
        std::thread::sleep(Duration::from_millis(delay_ms));
        write(path, contents).unwrap();
    }

    /// Writes `first`, keeps the file open for `delay_ms`, then writes `second`.
    fn write_in_parts(&self, path: String, first: Vec<u8>, second: Vec<u8>, delay_ms: u64) {
        let mut file = File::create(path).unwrap();
        file.write_all(&first).unwrap();
        file.flush().unwrap();
        std::thread::sleep(Duration::from_millis(delay_ms));
        file.write_all(&second).unwrap();
    }
}
