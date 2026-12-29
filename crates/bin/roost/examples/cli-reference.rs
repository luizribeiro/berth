use serde_json::json;

fn main() {
    let command = roost_forms::commands::reference(roost::command());
    println!(
        "{}",
        json!({ "command": command, "exitCodes": roost::EXIT_CODES })
    );
}
