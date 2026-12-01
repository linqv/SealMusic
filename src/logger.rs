use std::{
    fs,
    io::{self, Write},
};

use env_logger::Target;
use log::LevelFilter;

struct MultiWriter(io::Stdout, fs::File);

impl Write for MultiWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = self.0.write_all(buf);
        self.1.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = self.0.flush();
        self.1.flush()
    }
}

pub fn init_default_logger() {
    let log_path = home::home_dir().unwrap_or_default().join(".sealmusic.log");
    if fs::metadata(&log_path).is_ok_and(|meta| meta.len() > 10 * 1024 * 1024) {
        let _ = fs::remove_file(&log_path);
    }
    let target = match fs::OpenOptions::new().create(true).append(true).open(&log_path) {
        Ok(file) => Target::Pipe(Box::new(MultiWriter(io::stdout(), file))),
        Err(_) => Target::Stdout,
    };
    env_logger::builder()
        .format(|buf, record| {
            writeln!(
                buf,
                "[{} | {} | {}:{}] --> {}",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                record.level(),
                record.file().unwrap_or("unknown"),
                record.line().unwrap_or(0),
                record.args()
            )
        })
        .filter(None, LevelFilter::Info)
        .filter_module("zbus", LevelFilter::Warn)
        .target(target)
        .init();
}
