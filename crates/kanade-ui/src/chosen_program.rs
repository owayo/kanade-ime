// SPDX-License-Identifier: MIT
//! What names the program that the user chose as a file, for the exclusions
//! from learning.

/// The path of a program, or what to tell the user where it cannot be used.
pub fn name(path: &std::path::Path) -> Result<String, &'static str> {
    // The dialog has already replaced a shortcut with the program it starts.
    let program = path
        .extension()
        .is_some_and(|name| name.eq_ignore_ascii_case("exe"));
    if !program || !path.is_file() {
        return Err("実行ファイル（.exe）を選んでください。");
    }
    path.to_str()
        .filter(|path| kanade_ipc::learning_app_allowed(path, &[]))
        .map(str::to_owned)
        .ok_or("パスが長すぎるため登録できません。「入力欄を追加」から、ファイル名だけを入力してください。")
}

#[cfg(test)]
mod tests {
    use super::name;

    #[test]
    fn a_program_is_named_by_its_path_unless_that_is_too_long() {
        let folder = std::env::temp_dir().join(format!("kanade-chosen-{}", std::process::id()));
        let long = folder.join("長".repeat(80));
        std::fs::create_dir_all(&long).unwrap();
        let place = |path: std::path::PathBuf| {
            std::fs::write(&path, "").unwrap();
            path
        };
        let program = place(folder.join("Tool.EXE"));
        let other = place(folder.join("tool.txt"));
        let far = place(long.join("tool.exe"));
        let results = [&program, &other, &far, &folder].map(|path| name(path));
        std::fs::remove_dir_all(&folder).unwrap();
        let [program_name, other, far, folder] = results;
        assert_eq!(program_name.as_deref(), Ok(program.to_str().unwrap()));
        assert!(other.unwrap_err().contains(".exe"));
        assert!(far.unwrap_err().contains("ファイル名"));
        assert!(folder.unwrap_err().contains(".exe"));
    }
}
