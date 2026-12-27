//! `wagond hash-password` and `wagond generate-api-key`.
//!
//! Two small commands, because a credentials file nobody can produce is a
//! feature nobody turns on.
//!
//! The password is read from standard input and never from an argument. An
//! argument is visible in `ps` to every user on the machine, lands in the
//! shell history file, and is captured by any process accounting that is on
//! -- so a flag here would quietly undo the hashing it exists to perform.

use std::io::{IsTerminal, Read, Write};

pub fn hash_password(args: &[String]) -> std::process::ExitCode {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: wagond hash-password\n\n\
             Reads a password from standard input and prints its argon2 hash, for\n\
             the `password_hash` field of a user in the credentials file.\n\n\
             The password is not taken as an argument on purpose: arguments are\n\
             visible to every user on the machine through `ps`.\n\n\
             example:\n  \
             printf 'my-password' | wagond hash-password"
        );
        return std::process::ExitCode::SUCCESS;
    }
    if std::io::stdin().is_terminal() {
        eprint!("password: ");
        let _ = std::io::stderr().flush();
    }
    let mut password = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut password) {
        eprintln!("wagond: reading the password: {e}");
        return std::process::ExitCode::FAILURE;
    }
    // One trailing newline is the shell's, not the password's. Anything else
    // is left alone: a password may legitimately contain spaces.
    let password = password.strip_suffix('\n').unwrap_or(&password);
    let password = password.strip_suffix('\r').unwrap_or(password);
    if password.is_empty() {
        eprintln!("wagond: refusing to hash an empty password");
        return std::process::ExitCode::FAILURE;
    }
    match wagon_auth::secret::hash_password(password) {
        Ok(h) => {
            println!("{h}");
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("wagond: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

pub fn generate_api_key(args: &[String]) -> std::process::ExitCode {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: wagond generate-api-key [ID]\n\n\
             Prints a new API key secret and the credentials-file entry that\n\
             verifies it. The secret is shown once and cannot be recovered from\n\
             the file, so copy it now.\n\n\
             The client sends it as:\n  \
             Authorization: ApiKey base64(ID:SECRET)"
        );
        return std::process::ExitCode::SUCCESS;
    }
    let id = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .cloned()
        .unwrap_or_else(|| "my-client".to_string());
    if id.contains(wagon_auth::secret::API_KEY_SEPARATOR) {
        eprintln!(
            "wagond: an API key id may not contain {:?}, which separates it from the \
             secret on the wire",
            wagon_auth::secret::API_KEY_SEPARATOR
        );
        return std::process::ExitCode::FAILURE;
    }
    let key = wagon_auth::secret::generate_api_key();
    let header = base64_header(&id, &key.secret);

    // The secret goes to stdout and the commentary to stderr, so that
    // `wagond generate-api-key > key.txt` captures the secret and nothing else.
    println!("{}", key.secret);
    eprintln!();
    eprintln!("id:     {id}");
    eprintln!("secret: shown on stdout above -- it is not stored and cannot be shown again");
    eprintln!();
    eprintln!("credentials file entry:");
    eprintln!(r#"  "api_keys": {{"#);
    eprintln!(
        r#"    "{id}": {{"digest": "{}", "roles": ["your-role"]}}"#,
        key.digest
    );
    eprintln!(r#"  }}"#);
    eprintln!();
    eprintln!("client header:");
    eprintln!("  Authorization: ApiKey {header}");
    std::process::ExitCode::SUCCESS
}

fn base64_header(id: &str, secret: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(format!("{id}:{secret}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_decodes_to_id_and_secret() {
        use base64::Engine as _;
        let h = base64_header("client", "s3cret");
        let raw = base64::engine::general_purpose::STANDARD.decode(h).unwrap();
        assert_eq!(String::from_utf8(raw).unwrap(), "client:s3cret");
    }

    #[test]
    fn a_generated_entry_verifies_the_secret_it_printed() {
        // The whole point of the command: what it prints to the operator and
        // what it prints into the file have to be two halves of one key.
        let key = wagon_auth::secret::generate_api_key();
        assert!(wagon_auth::secret::api_key_matches(
            &key.secret,
            &key.digest
        ));
    }
}
