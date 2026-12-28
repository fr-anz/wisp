//! KWin scripts can call D-Bus but cannot export objects. Load a scoped
//! invocation and accept its reply only from the owner of org.kde.KWin.
use super::desktop::{Output, Snapshot};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::{io::Write, sync::Mutex, time::Duration};
use tokio::{sync::oneshot, time::timeout};

pub(super) const INSTALL: &str = "Run `wisp install --user` on KDE Plasma 6.";
const SCRIPT: &str = include_str!("../../../../kwin/wisp-kwin/contents/code/main.js");
const PATH: &str = "/dev/wisp/KWin";

pub(super) fn installed() -> bool {
    super::data_dirs()
        .into_iter()
        .map(|dir| dir.join("kwin/scripts/dev.wisp.kwin/contents/code/main.js"))
        .find(|p| p.is_file())
        .is_some_and(|p| std::fs::read(p).is_ok_and(|bytes| bytes == SCRIPT.as_bytes()))
}

#[zbus::proxy(
    interface = "org.kde.kwin.Scripting",
    default_service = "org.kde.KWin",
    default_path = "/Scripting",
    gen_blocking = false
)]
trait Scripting {
    #[zbus(name = "loadScript")]
    fn load_script(&self, path: &str, name: &str) -> zbus::Result<i32>;
    #[zbus(name = "unloadScript")]
    fn unload_script(&self, name: &str) -> zbus::Result<bool>;
}

#[zbus::proxy(
    interface = "org.kde.kwin.Script",
    default_service = "org.kde.KWin",
    gen_blocking = false
)]
trait Script {
    #[zbus(name = "run")]
    fn run(&self) -> zbus::Result<()>;
}

struct Receiver {
    owner: String,
    sender: Mutex<Option<oneshot::Sender<String>>>,
}
#[zbus::interface(name = "dev.wisp.KWin")]
impl Receiver {
    fn reply(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        json: String,
    ) -> zbus::fdo::Result<()> {
        if header.sender().map(|name| name.as_str()) != Some(self.owner.as_str()) {
            return Err(zbus::fdo::Error::AccessDenied("Expected KWin".into()));
        }
        if let Some(tx) = self.sender.lock().unwrap().take() {
            let _ = tx.send(json);
        }
        Ok(())
    }
}

async fn invoke(method: &str, argument: u64) -> Result<String> {
    ensure!(installed(), "{INSTALL}");
    let connection = zbus::Connection::session().await?;
    let owner = zbus::fdo::DBusProxy::new(&connection)
        .await?
        .get_name_owner("org.kde.KWin".try_into()?)
        .await?;
    let (tx, rx) = oneshot::channel();
    connection
        .object_server()
        .at(
            PATH,
            Receiver {
                owner: owner.to_string(),
                sender: Mutex::new(Some(tx)),
            },
        )
        .await?;
    let destination = connection
        .unique_name()
        .context("No session bus name")?
        .as_str();
    // Only the compiled-in source, a bus-assigned name and typed arguments
    // enter the temporary script. Never evaluate a modified installed file.
    let mut file = tempfile::Builder::new().suffix(".js").tempfile()?;
    writeln!(
        file,
        "{SCRIPT}\nwispRequest({}, {}, {argument});",
        serde_json::to_string(destination)?,
        serde_json::to_string(method)?
    )?;
    let name = format!("dev.wisp.kwin.{}", uuid::Uuid::new_v4().simple());
    let scripting = ScriptingProxy::builder(&connection)
        .destination(owner.clone())?
        .build()
        .await?;
    let id = scripting
        .load_script(file.path().to_str().context("Invalid script path")?, &name)
        .await?;
    ensure!(id >= 0, "KWin refused script");
    let result = timeout(Duration::from_millis(1200), async {
        ScriptProxy::builder(&connection)
            .destination(owner)?
            .path(format!("/Scripting/Script{id}"))?
            .build()
            .await?
            .run()
            .await?;
        Ok::<_, anyhow::Error>(rx.await?)
    })
    .await;
    ensure!(
        scripting.unload_script(&name).await?,
        "KWin failed to unload script"
    );
    result.context("KWin script timed out")?
}

async fn call(method: &str, argument: u64) -> Result<String> {
    timeout(Duration::from_secs(2), invoke(method, argument))
        .await
        .context("KWin timed out")?
        .with_context(|| format!("Wisp's KWin bridge is unavailable. {INSTALL}"))
}

#[derive(Deserialize)]
struct Raw {
    overview: bool,
    workspace: u64,
    output: Output,
    outputs: usize,
    windows: Vec<Value>,
}

fn decode(reply: &str) -> Result<Value> {
    let data: Value = serde_json::from_str(reply).context("Invalid KWin reply")?;
    ensure!(
        data["version"] == 1,
        "KWin bridge version mismatch. {INSTALL}"
    );
    ensure!(data["success"] != false, "KWin rejected request");
    Ok(data)
}
fn parse(reply: &str) -> Result<Snapshot> {
    let raw: Raw = serde_json::from_value(decode(reply)?)?;
    ensure!(
        raw.workspace > 0
            && raw.outputs > 0
            && raw.output.width > 0
            && raw.output.height > 0
            && raw.output.scale > 0.0,
        "Invalid KWin workspace or output"
    );
    let windows = Snapshot::windows_on(raw.windows, raw.workspace)?;
    ensure!(
        windows.windows(2).all(|w| w[0].id != w[1].id),
        "Ambiguous KWin identity"
    );
    Ok(Snapshot {
        overview: raw.overview,
        workspace: raw.workspace,
        output: raw.output,
        outputs: raw.outputs,
        windows,
    })
}
pub(super) async fn snapshot() -> Result<Snapshot> {
    parse(&call("Snapshot", 0).await?)
}
async fn focus(method: &str, id: u64) -> Result<()> {
    ensure!(
        decode(&call(method, id).await?)?["success"] == true,
        "Missing KWin focus acknowledgement"
    );
    Ok(())
}
pub(super) async fn focus_window(id: u64) -> Result<()> {
    ensure!(id < (1 << 52), "Invalid KWin window id");
    focus("FocusWindow", id).await
}
pub(super) async fn focus_workspace(index: u8) -> Result<()> {
    focus("FocusWorkspace", index.into()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[zbus::proxy(
        interface = "dev.wisp.KWin",
        default_service = "dev.wisp.KWin",
        default_path = "/dev/wisp/KWin",
        gen_blocking = false
    )]
    trait KWin {
        fn reply(&self, json: &str) -> zbus::Result<()>;
    }

    #[tokio::test]
    async fn reply_is_scoped_to_the_kwin_owner() -> Result<()> {
        use zbus::connection::{Builder, socket::Channel};
        let (tx, mut rx) = oneshot::channel();
        let receiver = Receiver {
            owner: ":1.10".into(),
            sender: Mutex::new(Some(tx)),
        };
        let (server, client) = Channel::pair();
        let guid = zbus::Guid::generate();
        let server = Builder::authenticated_socket(server, guid.clone())?
            .p2p()
            .serve_at(PATH, receiver)?
            .build();
        let client = Builder::authenticated_socket(client, guid)?.p2p().build();
        let (server, client) = tokio::try_join!(server, client)?;
        // A peer connection has no session bus to stamp a sender.
        let proxy = KWinProxy::new(&client).await?;
        assert!(proxy.reply("anonymous").await.is_err());
        let interface = server
            .object_server()
            .interface::<_, Receiver>(PATH)
            .await?;
        let receiver = interface.get().await;
        for sender in [":1.11", ":1.10"] {
            let msg = zbus::Message::method_call(PATH, "Reply")?
                .sender(sender)?
                .build(&"inventory")?;
            let result = receiver.reply(msg.header(), "inventory".into());
            if sender == ":1.10" {
                result?;
                assert_eq!(rx.try_recv()?, "inventory");
            } else {
                assert!(result.is_err());
                assert!(matches!(
                    rx.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn versioned_inventory_and_errors() {
        let window = json!({"id":4,"pid":55,"app_id":"kate","title":"notes","workspace_id":2,"is_focused":true,"layout":{"window_size":[200,100]}});
        let mut data = json!({"version":1,"workspace":2,"overview":false,"outputs":1,"output":{"x":0,"y":0,"width":1200,"height":800,"scale":1.25,"transform":"Normal"},"windows":[window,{"workspace_id":1}]});
        let snap = parse(&data.to_string()).unwrap();
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].pid, 55);
        assert!(snap.windows[0].is_focused);
        data["windows"][1] = window;
        assert!(parse(&data.to_string()).is_err());
        data["version"] = json!(2);
        assert!(
            parse(&data.to_string())
                .unwrap_err()
                .to_string()
                .contains(INSTALL)
        );
        assert!(parse("invalid").is_err());
        assert!(decode(r#"{"version":1,"success":false}"#).is_err());
    }

    #[test]
    fn scoped_script_contract() {
        let metadata: Value =
            serde_json::from_str(include_str!("../../../../kwin/wisp-kwin/metadata.json")).unwrap();
        assert_eq!(metadata["KPlugin"]["Id"], "dev.wisp.kwin");
        for token in [
            PATH,
            "dev.wisp.KWin",
            "Reply",
            "callDBus",
            "Snapshot",
            "FocusWindow",
            "FocusWorkspace",
            "workspace.windowList()",
            "workspace.activeWindow",
            "workspace.currentDesktop",
            "workspace.screens",
            "workspace.desktops",
            "wisp-cursor",
            "dev.wisp.Hud",
            "version: 1",
        ] {
            assert!(SCRIPT.contains(token), "missing {token}");
        }
        assert!(!SCRIPT.contains("registerDBusObject"));
    }
}
