use clap::{Args, Parser, Subcommand};

use crate::error::{Error, Result};
use crate::upload;

#[derive(Parser)]
#[command(
    name = "gh-agent-screenshot",
    about = "Upload images to GitHub via the Git Data API"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    Upload(UploadArgs),
    Prune(PruneArgs),
}

#[derive(Debug, PartialEq)]
pub enum WriteMode {
    PrintOnly,
    NewComment,
    UpdateComment(u64),
    EditBody,
}

#[derive(Args)]
#[group(required = false, multiple = false)]
pub struct WriteModeArgs {
    #[arg(long)]
    pub new_comment: bool,
    #[arg(long, value_name = "ID")]
    pub update_comment: Option<u64>,
    #[arg(long)]
    pub edit_body: bool,
    #[arg(long)]
    pub print_only: bool,
}

#[derive(Args)]
pub struct UploadArgs {
    #[arg(required = true)]
    pub files: Vec<std::path::PathBuf>,
    #[arg(long)]
    pub repo: String,
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub write_mode_args: WriteModeArgs,
    /// Replace the existing body/comment instead of appending to it.
    #[arg(long)]
    pub overwrite: bool,
}

#[derive(Args)]
#[group(required = true, multiple = false)]
pub struct TargetArgs {
    #[arg(long)]
    pub issue: Option<u32>,
    #[arg(long)]
    pub pr: Option<u32>,
}

#[derive(Args)]
pub struct PruneArgs {
    #[arg(long)]
    pub repo: String,
    #[arg(long)]
    pub dry_run: bool,
    #[arg(long)]
    pub confirm: bool,
    #[arg(long, default_value_t = 90)]
    pub older_than_days: u64,
}

pub fn split_repo(repo: &str) -> Result<(String, String)> {
    match repo.split_once('/') {
        Some((owner, name)) if !owner.is_empty() && !name.is_empty() && !name.contains('/') => {
            Ok((owner.to_string(), name.to_string()))
        }
        _ => Err(Error::InvalidInput(format!(
            "invalid --repo '{repo}': expected format 'owner/repo' (e.g. 'myorg/myrepo')"
        ))),
    }
}

impl UploadArgs {
    pub fn target(&self) -> upload::Target {
        if let Some(n) = self.target.issue {
            upload::Target::Issue(n)
        } else if let Some(n) = self.target.pr {
            upload::Target::Pr(n)
        } else {
            unreachable!("clap ArgGroup ensures one of --issue or --pr is set")
        }
    }

    pub fn write_mode(&self) -> WriteMode {
        let w = &self.write_mode_args;
        if w.print_only {
            WriteMode::PrintOnly
        } else if w.new_comment {
            WriteMode::NewComment
        } else if let Some(id) = w.update_comment {
            WriteMode::UpdateComment(id)
        } else {
            // --edit-body and the no-flag default both land here: append to the body.
            WriteMode::EditBody
        }
    }

    pub fn validate_overwrite(&self) -> Result<()> {
        if self.overwrite
            && matches!(
                self.write_mode(),
                WriteMode::PrintOnly | WriteMode::NewComment
            )
        {
            return Err(Error::InvalidInput(
                "--overwrite only applies to --edit-body / --update-comment or the default body append".into(),
            ));
        }
        Ok(())
    }

    pub fn split_repo(&self) -> Result<(String, String)> {
        split_repo(&self.repo)
    }
}

impl PruneArgs {
    pub fn split_repo(&self) -> Result<(String, String)> {
        split_repo(&self.repo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse_upload(args: &[&str]) -> std::result::Result<UploadArgs, clap::Error> {
        let full_args = ["gh-agent-screenshot", "upload"].iter().chain(args);
        match Cli::try_parse_from(full_args)?.command {
            Command::Upload(a) => Ok(a),
            _ => panic!("expected upload subcommand"),
        }
    }

    fn parse_flags(flags: &[&str]) -> std::result::Result<UploadArgs, clap::Error> {
        parse_upload(&[&["a.png", "--repo", "o/r", "--issue", "1"], flags].concat())
    }

    #[test]
    fn repo_must_be_exactly_owner_and_name() {
        assert_eq!(split_repo("o/r").unwrap(), ("o".into(), "r".into()));
        for bad in ["o", "/r", "o/", "a/b/c", "o/r/"] {
            assert!(split_repo(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn write_mode_defaults_to_edit_body() {
        let args = parse_flags(&[]).unwrap();
        assert_eq!(args.write_mode(), WriteMode::EditBody);
    }

    #[test]
    fn write_mode_new_comment() {
        let args = parse_flags(&["--new-comment"]).unwrap();
        assert_eq!(args.write_mode(), WriteMode::NewComment);
    }

    #[test]
    fn write_mode_update_comment() {
        let args = parse_flags(&["--update-comment", "123"]).unwrap();
        assert_eq!(args.write_mode(), WriteMode::UpdateComment(123));
    }

    #[test]
    fn write_mode_edit_body() {
        let args = parse_flags(&["--edit-body"]).unwrap();
        assert_eq!(args.write_mode(), WriteMode::EditBody);
    }

    #[test]
    fn write_mode_explicit_print_only() {
        let args = parse_flags(&["--print-only"]).unwrap();
        assert_eq!(args.write_mode(), WriteMode::PrintOnly);
    }

    #[test]
    fn write_mode_conflicting_flags_rejected() {
        let result = parse_flags(&["--new-comment", "--edit-body"]);
        assert!(
            result.is_err(),
            "conflicting write mode flags must be rejected by clap"
        );
    }

    #[test]
    fn multiple_files_accepted() {
        let args =
            parse_upload(&["a.png", "b.png", "c.png", "--repo", "o/r", "--issue", "1"]).unwrap();
        assert_eq!(args.files.len(), 3);
    }

    #[test]
    fn zero_files_rejected() {
        let result = parse_upload(&["--repo", "o/r", "--issue", "1"]);
        assert!(
            result.is_err(),
            "at least one file must be required, otherwise the default write mode appends \
             empty markdown to the issue/PR body for no reason"
        );
    }

    #[test]
    fn overwrite_flag_parses() {
        let args = parse_flags(&["--overwrite"]).unwrap();
        assert!(args.overwrite);
        assert!(!parse_flags(&[]).unwrap().overwrite);
    }

    #[test]
    fn validate_overwrite_rejected_with_print_only() {
        let args = parse_flags(&["--print-only", "--overwrite"]).unwrap();
        assert!(args.validate_overwrite().is_err());
    }

    #[test]
    fn validate_overwrite_rejected_with_new_comment() {
        let args = parse_flags(&["--new-comment", "--overwrite"]).unwrap();
        assert!(args.validate_overwrite().is_err());
    }

    #[test]
    fn validate_overwrite_allowed_with_edit_body_and_default() {
        let args = parse_flags(&["--overwrite"]).unwrap();
        assert!(args.validate_overwrite().is_ok());

        let args = parse_flags(&["--edit-body", "--overwrite"]).unwrap();
        assert!(args.validate_overwrite().is_ok());

        let args = parse_flags(&["--update-comment", "5", "--overwrite"]).unwrap();
        assert!(args.validate_overwrite().is_ok());
    }
}
