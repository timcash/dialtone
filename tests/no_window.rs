//! Windows regression tests verifying child process creation flags include `CREATE_NO_WINDOW`.

#[cfg(windows)]
mod windows_tests {
    use std::process::{Command, Stdio};

    #[test]
    fn no_window_flags_sets_create_no_window_and_preserves_existing_bits() {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        assert_eq!(dialtone::CREATE_NO_WINDOW, 0x0800_0000);
        assert_eq!(dialtone::no_window_flags(0), 0x0800_0000);
        assert_eq!(
            dialtone::no_window_flags(CREATE_NEW_PROCESS_GROUP),
            CREATE_NEW_PROCESS_GROUP | dialtone::CREATE_NO_WINDOW
        );
        assert_eq!(
            dialtone::no_window_flags(dialtone::CREATE_NO_WINDOW),
            dialtone::CREATE_NO_WINDOW
        );
    }

    #[test]
    fn apply_no_window_spawns_cmd_cleanly_without_console_window() {
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/c", "exit", "0"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        dialtone::apply_no_window(&mut cmd);

        let status = cmd.status().expect("spawn cmd.exe /c exit 0");
        assert_eq!(status.code(), Some(0));
    }

    #[test]
    fn exec_run_local_sync_succeeds_with_create_no_window() {
        let req = dialtone::exec::ExecRequest {
            shell: dialtone::exec::Shell::Powershell,
            command: "Write-Output 'no-window-ok'".to_string(),
            cwd: None,
            timeout_secs: Some(15),
            admin: false,
            admin_lease: None,
        };
        let resp = dialtone::exec::run_local_sync("test-node", &req).expect("run_local_sync");
        assert_eq!(resp.exit_code, 0, "stderr={}", resp.stderr);
        assert!(
            resp.stdout.contains("no-window-ok"),
            "stdout={:?}",
            resp.stdout
        );
    }

    #[test]
    fn persistent_shell_session_works_with_create_no_window() {
        let mgr = dialtone::shell::ShellManager::new("test-node");
        let sess = mgr
            .create_session("no-window-shell", dialtone::exec::Shell::Auto, None)
            .expect("create persistent shell session");
        let res = mgr
            .send_command(&sess.name, "echo shell-no-window-ok", Some(15))
            .expect("send command to persistent shell");
        assert_eq!(res.exit_code, 0, "stderr={}", res.stderr);
        assert!(
            res.stdout.contains("shell-no-window-ok"),
            "stdout={:?}",
            res.stdout
        );
        let _ = mgr.kill_session(&sess.name);
    }
}
