#[tokio::main]
async fn main() {
    perch_cli::init_tls_provider();
    let code = perch_cli::run_from_args(std::env::args_os()).await;
    std::process::exit(code.as_i32());
}
