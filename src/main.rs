use gh_agent_screenshot::auth;
use gh_agent_screenshot::cli::{Cli, Command, PruneArgs, UploadArgs, WriteMode};
use gh_agent_screenshot::error::{Error, Result};
use gh_agent_screenshot::git_data_api::GitHubClient;
use gh_agent_screenshot::prune::{run_prune, PruneMode};
use gh_agent_screenshot::upload::{self, Target};

use clap::Parser;

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("gh-agent-screenshot: {}", e);
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Upload(a) => upload_cmd(a).await,
        Command::Prune(a) => prune_cmd(a).await,
    }
}

async fn upload_cmd(args: UploadArgs) -> Result<()> {
    args.validate_overwrite()?;

    for path in &args.files {
        if !path.is_file() {
            return Err(Error::FileNotFound {
                path: path.display().to_string(),
            });
        }
    }

    let token = auth::get_token()?;
    let (owner, repo) = args.split_repo()?;
    let client = GitHubClient::new(token);

    let urls = upload::upload_batch(&client, &owner, &repo, &args.files, args.target()).await?;
    let markdown = upload::compose_markdown(&urls);

    match (args.write_mode(), args.overwrite) {
        (WriteMode::PrintOnly, _) => println!("{}", markdown),
        (WriteMode::NewComment, _) => {
            let id = client
                .create_comment(&owner, &repo, args.target().number(), &markdown)
                .await?;
            println!("{}", id);
        }
        (WriteMode::UpdateComment(id), true) => {
            client.update_comment(&owner, &repo, id, &markdown).await?
        }
        (WriteMode::UpdateComment(id), false) => {
            client.append_comment(&owner, &repo, id, &markdown).await?
        }
        (WriteMode::EditBody, overwrite) => match (args.target(), overwrite) {
            (Target::Issue(n), true) => {
                client.patch_issue_body(&owner, &repo, n, &markdown).await?
            }
            (Target::Issue(n), false) => {
                client
                    .append_issue_body(&owner, &repo, n, &markdown)
                    .await?
            }
            (Target::Pr(n), true) => client.patch_pr_body(&owner, &repo, n, &markdown).await?,
            (Target::Pr(n), false) => client.append_pr_body(&owner, &repo, n, &markdown).await?,
        },
    }
    Ok(())
}

async fn prune_cmd(args: PruneArgs) -> Result<()> {
    let mode = match (args.dry_run, args.confirm) {
        (true, false) => PruneMode::DryRun,
        (false, true) => PruneMode::Confirm,
        (true, true) => {
            return Err(Error::ApiError {
                status: 0,
                message: "--dry-run and --confirm cannot be used together; choose one.".into(),
            })
        }
        (false, false) => {
            return Err(Error::ApiError {
                status: 0,
                message: "prune requires either --dry-run (list stale refs) or --confirm (delete stale refs).".into(),
            })
        }
    };

    let (owner, repo) = args.split_repo()?;
    let token = auth::get_token()?;
    let client = GitHubClient::new(token);

    let report = run_prune(&client, &owner, &repo, args.older_than_days, mode).await?;

    for line in &report.stale_lines {
        println!("{}", line);
    }
    if !report.summary.is_empty() {
        println!("{}", report.summary);
    }
    Ok(())
}
