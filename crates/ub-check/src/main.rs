use std::process::ExitCode;

fn main() -> ExitCode {
    ub_runtime::init_cli_runtime();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = ub_check_lib::cli::run(&args);
    ExitCode::from((code & 0xff) as u8)
}
