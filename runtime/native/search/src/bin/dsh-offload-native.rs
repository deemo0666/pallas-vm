//! The app's native side of guest/offload as a command, for testing on a computer:
//! dsh-offload-native < request.json > answer (the encoded answer, see offload::encode).
use std::io::{Read, Write};

fn main() {
    let mut request = Vec::new();
    std::io::stdin().read_to_end(&mut request).unwrap();
    let answer = dsh_search::offload::run_json(&request, &|| false);
    std::io::stdout().write_all(&answer).unwrap();
}
