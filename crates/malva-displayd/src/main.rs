use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_displayd::SPEC, malva_displayd::run)
}
