#[tokio::main]
async fn main() {
    agent_devbox_cli::init_tls_provider();
    let code = agent_devbox_cli::run_from_args(std::env::args_os()).await;
    std::process::exit(code.as_i32());
}
