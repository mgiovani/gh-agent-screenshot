use crate::error::{Error, Result};

pub fn get_token() -> Result<String> {
    let out = std::process::Command::new("gh")
        .args(["auth", "token"])
        .output()
        .map_err(|_| Error::AuthFailure)?;

    if !out.status.success() {
        return Err(Error::AuthFailure);
    }

    let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if token.is_empty() {
        return Err(Error::AuthFailure);
    }

    Ok(token)
}
