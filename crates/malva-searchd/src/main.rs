use std::process::ExitCode;

fn main() -> ExitCode {
    malva_core::service::main(&malva_searchd::SPEC, malva_searchd::run)
}
