use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_clipd::SPEC, malva_clipd::run)
}
