use std::path::Path;
use std::process::Command;

const PROXY_PREFERENCES: &str = include_str!("proxy_preferences.js");

#[derive(Default)]
pub struct SystemProxy {
    lease: Option<serde_json::Value>,
}

impl SystemProxy {
    pub fn is_active(&self) -> bool {
        self.lease.is_some()
    }

    pub fn enable(&mut self, host: &str, port: &str) -> Result<(), String> {
        if self.is_active() {
            return Err("当前系统代理已由 TcpShow 接管".into());
        }
        if !cfg!(target_os = "macos") {
            return Err("系统代理目前只支持 macOS".into());
        }
        let result = self.change(host, port);
        if let Err(error) = result {
            if self.is_active() {
                self.disable()
                    .map_err(|restore| format!("{error}；恢复失败：{restore}"))?;
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn disable(&mut self) -> Result<(), String> {
        let Some(lease) = self.lease.as_ref() else {
            return Ok(());
        };
        let host = lease["host"]
            .as_str()
            .ok_or("无法读取接管时的代理地址")?
            .to_owned();
        let port = lease["port"]
            .as_u64()
            .ok_or("无法读取接管时的代理端口")?
            .to_string();
        self.change(&host, &port)
    }

    fn change(&mut self, host: &str, port: &str) -> Result<(), String> {
        let lease = serde_json::to_string(&self.lease).map_err(|e| e.to_string())?;
        let output = Command::new("/usr/bin/osascript")
            .args([
                "-l",
                "JavaScript",
                "-e",
                PROXY_PREFERENCES,
                host,
                port,
                &lease,
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
        }
        let response: serde_json::Value = serde_json::from_slice(&output.stdout)
            .map_err(|e| format!("无法读取系统代理状态：{e}"))?;
        let lease = response.get("lease").ok_or("系统未返回接管状态")?;
        self.lease = (!lease.is_null()).then(|| lease.clone());
        match response["error"].as_str() {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }
}

pub fn trust_cert(path: &Path) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Err("自动信任证书目前只支持 macOS，请手动导入证书".into());
    }
    if cert_trusted(path) {
        return Ok(());
    }
    let script = r#"on run argv
        set certificatePath to quoted form of (item 1 of argv)
        do shell script "/usr/bin/security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain " & certificatePath with administrator privileges
    end run"#;
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", script])
        .arg(path)
        .output()
        .map_err(|err| err.to_string())?;
    if output.status.success() {
        return if cert_trusted(path) {
            Ok(())
        } else {
            Err("证书已导入，系统尚未信任当前 CA，请检查钥匙串中的信任设置".into())
        };
    }
    let mut message = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if message.is_empty() {
        message = String::from_utf8_lossy(&output.stdout).trim().to_string();
    }
    if message.is_empty() {
        message = "系统拒绝了证书安装".into();
    }
    Err(message)
}

pub fn cert_trusted(path: &Path) -> bool {
    cfg!(target_os = "macos")
        && Command::new("/usr/bin/security")
            .args(["verify-cert", "-p", "basic", "-l", "-L", "-q", "-c"])
            .arg(path)
            .output()
            .is_ok_and(|output| output.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn restores_only_owned_protocols_in_isolated_preferences() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("preferences.plist");
        let fixture = r#"
function run(argv) {
    const prefs = $.SCPreferencesCreate(null, $("TcpShow tests"), $(argv[0]));
    const root = "/NetworkServices/test-service";
    const path = root + "/Proxies";
    const host = "127.0.0.1";
    const port = 8888;
    const settings = () => ObjC.deepUnwrap(readPath(prefs, path));
    const write = (path, dict) => {
        checked($.SCPreferencesPathSetValue(prefs, $(path), $(dict)), "fixture set");
    };
    const toggle = (lease, apply = () => true) => update(prefs, "test-service", host, port, lease, () => true, apply);
    const expect = (ok, message) => { if (!ok) throw Error(message); };

    write(root, {UserDefinedName: "fixture"});
    let lease = toggle(null).lease;
    expect(settings().HTTPPort === port && settings().HTTPSProxy === host, "install both protocols");
    expect(toggle(lease).lease === null && readPath(prefs, path).isNil(), "restore absent preferences");

    write(path, {HTTPEnable: 0, HTTPProxy: "original", HTTPPort: 3128,
        HTTPSEnable: 1, HTTPSProxy: "secure", HTTPSPort: 4443, ExceptionsList: ["localhost"]});
    lease = toggle(null).lease;
    const outside = settings();
    outside.HTTPSPort = 9000;
    outside.ExceptionsList = ["example.test"];
    write(path, outside);
    expect(toggle(lease).lease === null, "release ownership");
    const after = settings();
    expect(after.HTTPEnable === 0 && after.HTTPProxy === "original" && after.HTTPPort === 3128,
        "restore disabled proxy with saved endpoint");
    expect(after.HTTPSPort === 9000 && after.HTTPSProxy === host, "preserve external edit");
    expect(after.ExceptionsList[0] === "example.test", "preserve unrelated key");

    write(path, {HTTPEnable: 1, HTTPProxy: "original", HTTPPort: 1234});
    lease = toggle(null, () => false).lease;
    expect(lease.pendingApply, "retain lease after failed apply");
    expect(toggle(lease).lease === null && settings().HTTPProxy === "original", "retry rollback");
    write(path, {ProxyAutoConfigEnable: 1});
    let blocked = false;
    try { toggle(null); } catch (_) { blocked = true; }
    expect(blocked && settings().HTTPEnable === undefined, "preflight PAC");
    return "ok";
}"#;
        let script = format!("{PROXY_PREFERENCES}\n{fixture}");
        let output = Command::new("/usr/bin/osascript")
            .args(["-l", "JavaScript", "-e", &script])
            .arg(&file)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ok");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn fresh_ca_with_the_app_name_is_untrusted() {
        let directory = tempfile::tempdir().unwrap();
        let ca = crate::ca::Ca::load_or_create_in(directory.path()).unwrap();
        assert!(!cert_trusted(&ca.cert_path()));
        assert!(!cert_trusted(&directory.path().join("missing.pem")));
    }
}
