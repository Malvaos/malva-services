use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_powerd::SPEC, malva_powerd::run)
}
