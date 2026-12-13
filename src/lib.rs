use std::{
    fs,
    io::{ErrorKind, IsTerminal},
    path::Path,
    sync::Arc,
};

use ariadne::Source;

// mod error;
pub mod analyser;
pub mod common;
pub mod error;
pub mod log;
pub mod model;
pub mod nodehasher;
pub mod parser;
pub mod process;
pub mod store;
pub mod util;

use clap::{Parser, Subcommand};
use model::rule::database::Database;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

use crate::{
    error::Errors,
    model::{
        eval::{self, Lookup, Resolved, ResolvedRef},
        rule::{ModuleId, Modules},
        value::WithDisplayCtxExt,
    },
};
use log::blog;

#[derive(clap::Parser, Debug)]
#[command(name = "myapp")]
struct Cli {
    /// Buildfile
    #[arg(
        short,
        long,
        global = true,
        value_name = "PATH",
        default_value = "Buildfile"
    )]
    file: PathBuf,

    #[arg(short, long, global = true, value_name = "PATH")]
    working_dir: Option<PathBuf>,

    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    #[arg(short, long, global = true)]
    quiet: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Validate the Buildfile
    Check,

    /// Run one or more targets
    Run {
        #[arg(required = true)]
        request: String,
    },
    /// List available targets
    Targets,

    /// List available targets
    Rules,

    /// Debug commands
    Debug(DebugArgs),
}

#[derive(clap::Args, Debug)]
struct DebugArgs {
    #[command(subcommand)]
    command: DebugCommand,
}

#[derive(clap::Args, Debug)]
struct DumpDatabaseArgs {
    #[arg(long)]
    /// Dump database entries without resolving them against the
    /// buildfile and without deduplicating them`
    raw: bool,
}

#[derive(Subcommand, Debug)]
enum DebugCommand {
    /// Dump tokens.
    DumpTokens,

    /// Dump parsed AST
    DumpParse,

    /// Dump parsed and resolved buildfile
    DumpDecls,

    /// Dump contents of the database
    DumpDatabase(DumpDatabaseArgs),
}

impl Cli {
    fn log_level(&self) -> tracing::Level {
        if self.quiet {
            tracing::Level::ERROR
        } else {
            match self.verbose {
                0 => tracing::Level::WARN,
                1 => tracing::Level::INFO,
                2 => tracing::Level::DEBUG,
                _ => tracing::Level::TRACE,
            }
        }
    }

    fn get_working_dir(&self) -> Result<PathBuf, std::io::Error> {
        Ok(match &self.working_dir {
            None => std::env::current_dir()?,
            Some(working_dir) => {
                let cwd = std::path::absolute(working_dir)?;
                cwd
            }
        })
    }
}

fn parse<'a>(src: &'a str) -> parser::parser::Ast<'a> {
    match parser::parser::parse_str(&src) {
        Ok(ast) => ast,
        Err(errs) => {
            for err in errs {
                error::report(&err)
                    .print(Source::from(&src))
                    .expect("ariadne: print error");
            }
            std::process::exit(1);
        }
    }
}

fn resolve<'a>(
    src: &'a str,
    ast: parser::parser::Ast<'a>,
    module: ModuleId,
    cwd: &Path,
) -> Resolved<lasso::Rodeo> {
    match ast.resolve(module, cwd) {
        Ok(decls) => decls,
        Err(error::Errors(errs)) => {
            for err in errs {
                error::report(&err)
                    .print(Source::from(&src))
                    .expect("ariadne: print error");
            }
            std::process::exit(1);
        }
    }
}

fn read_file(path: &Path) -> String {
    match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            blog!(error,
                "Source file {} not found, consider passing --file or check that the file exists",
                path.to_string_lossy()
            );
            std::process::exit(1);
        }
        Err(e) => {
            blog!(
                error,
                "Error reading build file {}: {e}",
                path.to_string_lossy()
            );
            std::process::exit(1);
        }
    }
}

pub fn run(
    cwd: &Path,
    src: &str,
    request: impl AsRef<str>,
) -> Result<Vec<model::rule::TargetReport>, error::Spanned<eval::Error>> {
    let request = request.as_ref();
    let ast = parse(&src);
    let mut resolved = resolve(&src, ast, Default::default(), cwd);
    let database = Database::load(cwd.join("build.db"), true, &mut resolved)
        .unwrap()
        .unwrap();
    let resolved = Resolved {
        functions: resolved.functions,
        resolver: resolved.resolver.into_resolver(),
        records: resolved.records,
        target_types: resolved.target_types,
        rules: resolved.rules,
        modules: resolved.modules,
    };

    let rule = match resolved.rules.find_by_target(&request) {
        Ok(t) => t,
        Err(e) => {
            blog!(error, "{}", e);
            std::process::exit(1)
        }
    };
    let resolved_ref = ResolvedRef::from(&resolved);
    let target_type = resolved_ref.get(rule.kind);
    let target = target_type
        .target_from_name(resolved_ref, &request)
        .expect("construct target from name");

    let mut scheduler = model::rule::Scheduler::new(cwd.to_owned(), database);

    scheduler.demand_all(resolved_ref, &vec![target])
}

pub fn run_main() -> Result<(), std::io::Error> {
    if std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none()
    {
        yansi::enable();
    } else {
        yansi::disable();
    }

    let cli = Cli::parse();
    let cwd = cli.get_working_dir()?;
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::builder()
                .with_default_directive(cli.log_level().into())
                .from_env_lossy(),
        ) // RUST_LOG=builder=debug
        .with_target(false)
        .init();

    match cli.command {
        Command::Check => {
            let src = Arc::new(read_file(&cli.file));
            let ast = parse(&src);
            let _ = resolve(&src, ast, Default::default(), &cwd);
            println!("Source file {:?} checked without errors", &cli.file);
        }
        Command::Run { request } => {
            let src = Arc::from(read_file(&cli.file).as_str());
            let source = Source::from(Arc::clone(&src));

            match run(&cwd, &src, &request) {
                Err(err) => {
                    blog!(error, "Build failed");
                    error::report(&err)
                        .print(&source)
                        .expect("ariadne: print error");
                    std::process::exit(1)
                }
                Ok(res) => {
                    blog!(info, "Build finished");
                    eprintln!("\nTarget report (in starting order):");
                    for report in res {
                        report.pprint(&source);
                    }
                }
            };
        }
        Command::Targets => {
            let src = Arc::new(read_file(&cli.file));
            let ast = parse(&src);
            let resolved = resolve(&src, ast, Default::default(), &cwd);
            for name in resolved.rules.targets() {
                println!("{:?}", name);
            }
        }

        Command::Rules => {
            let src = Arc::new(read_file(&cli.file));
            let ast = parse(&src);
            let resolved = resolve(&src, ast, Default::default(), &cwd);
            for rule in resolved.rules.0.iter() {
                println!("{}", rule.pattern.with_ctx(&resolved));
                println!("  hash: {}", rule.hash)
            }
        }

        Command::Debug(debug_args) => match debug_args.command {
            DebugCommand::DumpTokens => {
                let src = Arc::new(read_file(&cli.file));
                let tokens: Vec<(
                    Result<parser::lexer::Token, _>,
                    logos::Span,
                )> = parser::lexer::Tokenizer::new(src.as_str()).collect();
                for tok in tokens {
                    println!("{:?}", tok);
                }
            }

            DebugCommand::DumpParse => {
                let src = Arc::new(read_file(&cli.file));
                let ast = parse(&src);
                println!("{:?}", ast)
            }

            DebugCommand::DumpDecls => {
                let src = Arc::new(read_file(&cli.file));
                let ast = parse(&src);
                let decls = resolve(&src, ast, Default::default(), &cwd);
                println!("{:?}", decls)
            }

            DebugCommand::DumpDatabase(args) => {
                if args.raw {
                    match Database::load_and_dump_raw(
                        cwd.join("build.db"),
                        false,
                    ) {
                        Ok(()) => (),
                        Err(e) => {
                            eprintln!("Reading database failed with: {e}")
                        }
                    }
                } else {
                    let src = Arc::from(read_file(&cli.file).as_str());
                    let source = Source::from(Arc::clone(&src));

                    let ast = parse(&src);
                    let mut resolved =
                        resolve(&src, ast, Default::default(), &cwd);
                    let database = Database::load(
                        cwd.join("build.db"),
                        true,
                        &mut resolved,
                    )
                    .unwrap()
                    .unwrap();
                    database
                        .dump((&resolved).into(), std::io::stdout().lock())
                        .unwrap();
                }
            }
        },
    }
    Ok(())
}

pub fn main() {
    match run_main() {
        Ok(()) => (),
        Err(e) => {
            tracing::error!("Program failed with error: {}", e);
            std::process::exit(1)
        }
    }
}
