use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_netd::SPEC, malva_netd::run)
}
