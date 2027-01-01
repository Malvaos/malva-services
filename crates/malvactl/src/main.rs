use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dirs = malva_core::paths::Dirs::from_env();
    let cwd = std::env::current_dir().unwrap_or_else(|_| "/".into());
    let stdout = std::io::stdout();
    let mut out = std::io::LineWriter::new(stdout.lock());
    let code = malvactl::run(&args, &malvactl::Env { dirs: &dirs, cwd }, &mut out, &mut std::io::stderr());
    let _ = out.flush();
    ExitCode::from(code)
}
