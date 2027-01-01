use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_thumbd::SPEC, malva_thumbd::run)
}
