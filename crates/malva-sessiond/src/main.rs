use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_sessiond::SPEC, malva_sessiond::run)
}
