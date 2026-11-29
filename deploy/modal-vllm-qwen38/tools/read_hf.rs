// Reads the Hugging Face token out of the Manarouter vault so it can be handed to Modal.
// Writes ONLY the token to stdout -- no logging, no fingerprint -- so the caller can pipe it
// into a secret store without it ever landing in a log, a shell history, or a chat transcript.
fn main() {
    let vault = match mr_core::secret::Vault::open_default() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("vault open failed: {e}");
            std::process::exit(1);
        }
    };
    let id = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "hf:main".to_string());
    match vault.get(&id) {
        Ok(Some(v)) => print!("{v}"),
        Ok(None) => {
            eprintln!("no secret at {id}");
            std::process::exit(2);
        }
        Err(e) => {
            eprintln!("vault read failed: {e}");
            std::process::exit(3);
        }
    }
}
