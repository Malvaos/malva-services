use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_settingsd::SPEC, malva_settingsd::run)
}
