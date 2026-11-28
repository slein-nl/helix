use anyhow::{Context, Result};
use helix_term::{
    application::Application,
    cli::{self, Command, Startup},
};

fn main() -> Result<()> {
    let exit_code = main_impl()?;
    std::process::exit(exit_code);
}

#[tokio::main]
async fn main_impl() -> Result<i32> {
    let startup = match cli::prepare("hx", false)? {
        Command::Exit(code) => return Ok(code),
        Command::Start(startup) => startup,
    };
    let Startup {
        args,
        config,
        lang_loader,
        workspace_trust,
    } = *startup;
    let mut app = Application::new(args, config, lang_loader, workspace_trust)
        .context("unable to start Helix")?;
    app.run_terminal().await
}
