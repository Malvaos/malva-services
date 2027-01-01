use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_mountd::SPEC, malva_mountd::run)
}
