use tauri::Manager;

// Learn more about Tauri commands at https://tauri.app/develop/calling-rust/
#[tauri::command]
fn greet(name: &str) -> String {
    format!("Hello, {}! You've been greeted from Rust!", name)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let data_dir = app
                .path()
                .app_data_dir()
                .expect("无法定位 app data 目录");
            std::fs::create_dir_all(&data_dir).expect("无法创建 app data 目录");
            let db_path = data_dir.join("shuati.db");
            let db_path_str = db_path.to_string_lossy().into_owned();
            tauri::async_runtime::block_on(async move {
                let db = shuati_core::db::connect(&db_path_str)
                    .await
                    .unwrap_or_else(|e| panic!("SurrealDB 连接失败 {db_path_str}: {e}"));
                shuati_core::db::migrate(&db)
                    .await
                    .unwrap_or_else(|e| panic!("SurrealDB 迁移失败: {e}"));
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![greet])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
