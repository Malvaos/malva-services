use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_trashd::SPEC, malva_trashd::run)
}
