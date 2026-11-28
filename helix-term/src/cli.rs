use crate::args::Args;
use crate::config::{Config, ConfigLoadError};
use anyhow::{Context, Error, Result};
use helix_loader::VERSION_AND_GIT_HASH;

fn setup_logging(verbosity: u64) -> Result<()> {
    let level = match verbosity {
        0 => log::LevelFilter::Warn,
        1 => log::LevelFilter::Info,
        2 => log::LevelFilter::Debug,
        _3_or_more => log::LevelFilter::Trace,
    };

    crate::logging::init_file(level, &helix_loader::log_file())?;

    Ok(())
}

pub struct Startup {
    pub args: Args,
    pub config: Config,
    pub lang_loader: helix_core::syntax::Loader,
    pub workspace_trust: helix_loader::workspace_trust::WorkspaceTrust,
}

pub enum Command {
    Exit(i32),
    Start(Box<Startup>),
}

pub fn prepare(binary_name: &str, graphical: bool) -> Result<Command> {
    let args = Args::parse_args().context("could not parse arguments")?;

    helix_loader::initialize_config_file(args.config_file.clone());
    helix_loader::initialize_log_file(args.log_file.clone());

    // Help has a higher priority and should be handled separately.
    if args.display_help {
        print!(
            "\
{} {}
{}
{}

USAGE:
    {binary_name} [FLAGS] [files]...

ARGS:
    <files>...    Set the input file to use, position can also be specified via file[:row[:col]]

FLAGS:
    -h, --help                     Print help information
    --strict                       Bail on error for commands that can fail.
    --tutor                        Load the tutorial
    --health [CATEGORY]            Check for potential errors in editor setup
                                   CATEGORY can be a language or one of 'clipboard', 'languages',
                                   'all-languages' or 'all'. 'languages' is filtered according to
                                   user config, 'all-languages' and 'all' are not. If not specified,
                                   the default is the same as 'all', but with languages filtering.
    -g, --grammar {{fetch|build}}    Fetch or builds tree-sitter grammars listed in languages.toml.
    -c, --config <file>            Specify a file to use for configuration
    -v                             Increase logging verbosity each use for up to 3 times
    --log <file>                   Specify a file to use for logging
                                   (default file: {})
    -V, --version                  Print version information
    --diff, -d                     Open two files side-by-side in diff mode.
                                   Each path accepts a file:line or file:line:col suffix.
    --vsplit                       Split all given files vertically into different windows
    --hsplit                       Split all given files horizontally into different windows
    -w, --working-dir <path>       Specify an initial working directory
    +[N]                           Open the first given file at line number N, or the last line, if
                                   N is not specified.
",
            env!("CARGO_PKG_NAME"),
            VERSION_AND_GIT_HASH,
            env!("CARGO_PKG_AUTHORS"),
            env!("CARGO_PKG_DESCRIPTION"),
            helix_loader::default_log_file().display(),
        );
        return Ok(Command::Exit(0));
    }

    if args.display_version {
        println!("helix {}", VERSION_AND_GIT_HASH);
        return Ok(Command::Exit(0));
    }

    if args.health {
        if let Err(err) = crate::health::print_health(args.health_arg) {
            // Piping to for example `head -10` requires special handling:
            // https://stackoverflow.com/a/65760807/7115678
            if err.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(err.into());
            }
        }

        return Ok(Command::Exit(0));
    }

    if args.fetch_grammars {
        helix_loader::grammar::fetch_grammars(args.strict)?;
        return Ok(Command::Exit(0));
    }

    if args.build_grammars {
        helix_loader::grammar::build_grammars(None, args.strict)?;
        return Ok(Command::Exit(0));
    }

    setup_logging(args.verbosity).context("failed to initialize logging")?;

    // NOTE: Set the working directory early so the correct configuration is loaded. Be aware that
    // Application::new() depends on this logic so it must be updated if this changes.
    if let Some(path) = &args.working_directory {
        helix_stdx::env::set_current_working_dir(path)?;
    } else if let Some((path, _)) = args.files.first().filter(|p| p.0.is_dir()) {
        // If the first file is a directory, it will be the working directory unless -w was specified
        helix_stdx::env::set_current_working_dir(path)?;
    } else if let Err(err) = std::env::current_dir() {
        eprintln!("Couldn't determine the current working directory: {err}");
        eprintln!("Check that it still exists, or pass an initial directory with `--working-dir`");
        return Ok(Command::Exit(1));
    }

    let config = match Config::load_default() {
        Ok(config) => config,
        Err(ConfigLoadError::Error(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            Config::default()
        }
        Err(ConfigLoadError::Error(err)) => return Err(Error::new(err)),
        Err(ConfigLoadError::BadConfig(err)) => {
            eprintln!("Bad config: {}", err);
            if !graphical {
                eprintln!("Press <ENTER> to continue with default config");
                use std::io::Read;
                let _ = std::io::stdin().read(&mut []);
            }
            Config::default()
        }
    };

    let workspace_trust =
        helix_loader::workspace_trust::WorkspaceTrust::new((&config.editor.workspace_trust).into());

    let lang_loader =
        helix_core::config::user_lang_loader(&workspace_trust).unwrap_or_else(|err| {
            eprintln!("{}", err);
            if !graphical {
                eprintln!("Press <ENTER> to continue with default language config");
                use std::io::Read;
                let _ = std::io::stdin().read(&mut []);
            }
            helix_core::config::default_lang_loader()
        });

    Ok(Command::Start(Box::new(Startup {
        args,
        config,
        lang_loader,
        workspace_trust,
    })))
}
