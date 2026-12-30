//! Another account can make demo mode's settings folder in /tmp first and fill it with links
//! (#612). The program must end instead of saving through them.

use std::process::Command;

const CHILD: &str = "RGBGUI_TEST_PLANTED";

/// The library in demo mode, in a process of its own: this test again, started by a shell that
/// plants the folder and keeps its process number and start time through `exec`.
#[test]
fn a_planted_demo_folder_is_never_saved_through() {
    if std::env::var_os(CHILD).is_some() {
        let settings = [("day".to_string(), "rainbow".to_string())].into();
        let _ = rgbgui::config::save_in(rgbgui::config::SCENES, "scenes", &settings);
        return;
    }
    let tmp = std::env::temp_dir().join(format!("rgbgui-planted-{}", std::process::id()));
    std::fs::create_dir(&tmp).unwrap();
    let victim = tmp.join("victim");
    std::fs::write(&victim, "alias ls='ls --color'\necho hello\n").unwrap();
    let before = std::fs::read(&victim).unwrap();
    let plant = r#"
        start=$(sed 's/.*) //' /proc/$$/stat | cut -d ' ' -f 20)
        dir=$TMPDIR/rgbgui-demo-config-$$-$start
        mkdir -m "$1" "$dir" && mkdir "$dir/rgbgui" || exit 9
        ln -s "$TMPDIR/victim" "$dir/rgbgui/scenes.conf"
        printf '[x]\na=planted\n[scenes]\n' > "$dir/rgbgui/scenes.conf.bak"
        exec "$2" --exact a_planted_demo_folder_is_never_saved_through --nocapture"#;
    let run = |mode: &str| {
        Command::new("sh")
            .args(["-c", plant, "sh", mode])
            .arg(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .env("RGBGUI_MOCK", "1")
            .env("TMPDIR", &tmp)
            .output()
            .unwrap()
    };
    let out = run("777");
    let after = std::fs::read(&victim).unwrap();
    // one that only the user can write to is used, links and all: it's the user's own
    let own = run("755");
    let own_after = std::fs::read(&victim).unwrap();
    std::fs::remove_dir_all(&tmp).unwrap();
    assert_eq!(after, before, "the save went through the link");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("rgbgui-demo-config-"), "{said}");
    assert_eq!(out.status.code(), Some(1), "{said}");
    // proves that the folder was planted under the right name
    assert_eq!(own.status.code(), Some(0));
    assert_ne!(own_after, before);
}
