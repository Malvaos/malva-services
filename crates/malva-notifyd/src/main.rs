use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_notifyd::SPEC, malva_notifyd::run)
}
