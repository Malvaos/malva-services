use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_alarmd::SPEC, malva_alarmd::run)
}
