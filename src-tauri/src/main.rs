#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--worker") {
        let rule_id = args.get(2).expect("missing rule id");
        let data_dir = args.get(3).expect("missing data directory");
        dingtalk_cursor_lib::run_worker(rule_id, data_dir);
        return;
    }
    dingtalk_cursor_lib::run();
}
