use std::collections::HashMap;
use std::sync::Mutex;

static LAST_SHA: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

pub fn should_process(key: &str, sha: &str) -> bool {
    let mut guard = LAST_SHA.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some(prev) = map.get(key) {
        if prev == sha { return false; }
    }
    map.insert(key.to_string(), sha.to_string());
    true
}
