/// Resolved credentials — username and password, ready to use.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

/// Resolve credentials from the given sources in priority order:
/// CLI flag → environment variable (already folded in by Clap's `env`) → interactive prompt.
///
/// `username_opt` and `password_opt` already contain the result of Clap env resolution,
/// so we only need to fall back to interactive prompting here.
pub fn resolve_credentials(
    username_opt: Option<String>,
    password_opt: Option<String>,
) -> Result<Credentials, String> {
    let username = match username_opt {
        Some(u) => u,
        None => prompt_username()?,
    };

    let password = match password_opt {
        Some(p) => p,
        None => prompt_password()?,
    };

    Ok(Credentials { username, password })
}

fn prompt_username() -> Result<String, String> {
    eprint!("Username: ");
    let mut input = String::new();
    std::io::stdin()
        .read_line(&mut input)
        .map_err(|e| format!("Failed to read username: {e}"))?;
    let trimmed = input.trim().to_string();
    if trimmed.is_empty() {
        return Err("Username cannot be empty".into());
    }
    Ok(trimmed)
}

fn prompt_password() -> Result<String, String> {
    rpassword::prompt_password("Password: ").map_err(|e| format!("Failed to read password: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_credentials_both_provided() {
        let creds = resolve_credentials(
            Some("admin".into()),
            Some("secret".into()),
        )
        .unwrap();
        assert_eq!(creds.username, "admin");
        assert_eq!(creds.password, "secret");
    }

    #[test]
    fn test_resolve_credentials_username_only_needs_password_prompt() {
        // When password is None, it would prompt — we can't test that in CI without a TTY.
        // We verify that having both Some values works correctly and does NOT prompt.
        let creds = resolve_credentials(Some("user".into()), Some("pass".into())).unwrap();
        assert_eq!(creds.username, "user");
        assert_eq!(creds.password, "pass");
    }

    #[test]
    fn test_credentials_clone() {
        let creds = Credentials {
            username: "u".into(),
            password: "p".into(),
        };
        let clone = creds.clone();
        assert_eq!(clone.username, "u");
        assert_eq!(clone.password, "p");
    }
}
