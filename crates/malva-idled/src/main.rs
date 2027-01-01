use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_idled::SPEC, malva_idled::run)
}
