use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_portald::SPEC, malva_portald::run)
}
