use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::herdr_cli::{HerdrCli, hc_agent_name, hc_status_state};
use crate::{RoadError, RoadResult};

const AUTOMATIC_INPUT: u8 = 6;
const MAX_FRAME: usize = 16 * 1024 * 1024;

fn frame(stream: &mut UnixStream, channel: u32, kind: u8, data: &[u8]) -> RoadResult<()> {
    if data.len() > MAX_FRAME {
        return Err(RoadError::other(
            "Image paste exceeds the terminal frame limit",
        ));
    }
    stream.write_all(&channel.to_le_bytes())?;
    stream.write_all(&[kind])?;
    stream.write_all(&(data.len() as u32).to_le_bytes())?;
    stream.write_all(data)?;
    Ok(())
}

fn result(reply: Value, id: u64) -> RoadResult<Value> {
    if reply["id"] != id || reply["result"].is_null() {
        return Err(RoadError::Herdr(
            reply["error"]["message"]
                .as_str()
                .unwrap_or("Unexpected hc response")
                .to_owned(),
        ));
    }
    Ok(reply["result"].clone())
}

fn attach(stream: &mut BufReader<UnixStream>, address: &str, info: &Value) -> RoadResult<u32> {
    let hello = json!({"jsonrpc":"2.0","id":1,"method":"hello",
        "params":{"generation":1,"framed":true,"features":["automatic_input"]}});
    writeln!(stream.get_mut(), "{hello}")?;
    let mut line = String::new();
    stream.by_ref().take(65536).read_line(&mut line)?;
    let agreed = result(serde_json::from_str(&line)?, 1)?;
    if agreed["generation"] != 1 || agreed["framed"] != true {
        return Err(RoadError::other("Update hc to support framed input"));
    }

    let request = json!({"jsonrpc":"2.0","id":2,"method":"terminal.attach",
        "params":{"terminal":address,"cols":info["cols"],"rows":info["rows"]}});
    frame(stream.get_mut(), 0, 0, &serde_json::to_vec(&request)?)?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        let mut header = [0; 9];
        stream.read_exact(&mut header)?;
        let length = u32::from_le_bytes(header[5..].try_into().unwrap()) as usize;
        if length > MAX_FRAME {
            return Err(RoadError::Herdr("Invalid hc frame size".into()));
        }
        let mut payload = vec![0; length];
        stream.read_exact(&mut payload)?;
        if header[..5] != [0; 5] {
            continue;
        }
        let attached = result(serde_json::from_slice(&payload)?, 2)?;
        let terminal = &attached["terminal"];
        if attached["automatic_input"] != true {
            return Err(RoadError::other(
                "Update hc to support automatic image paste",
            ));
        }
        if terminal["address"] != address
            || !info["created_ms"].is_u64()
            || terminal["created_ms"] != info["created_ms"]
            || terminal["cwd"] != info["cwd"]
            || terminal["state"] != "live"
            || !matches!(hc_agent_name(terminal).as_str(), "claude-code" | "claude")
            || hc_status_state(terminal) != "idle"
        {
            return Err(RoadError::other(
                "Expected a fresh, idle Claude Code session",
            ));
        }
        return attached["channel"]
            .as_u64()
            .and_then(|channel| u32::try_from(channel).ok())
            .filter(|channel| *channel > 0)
            .ok_or_else(|| RoadError::other("Missing hc terminal channel"));
    }
    Err(RoadError::other("Timed out attaching to the coordinator"))
}

fn image_draft(text: &str, count: usize) -> bool {
    let Some((_, input)) = text.rsplit_once('❯') else {
        return false;
    };
    let Some((draft, _)) = input.split_once("\n──") else {
        return false;
    };
    let draft = draft.replace(char::is_whitespace, "");
    let expected = (1..=count)
        .map(|index| format!("[Image#{index}]"))
        .collect::<String>();
    draft == expected
}

pub(crate) fn paste(
    target: &HerdrCli,
    pane: &str,
    info: &Value,
    images: &[String],
) -> RoadResult<()> {
    let address = target.hc_addr(pane);
    let mut paste = String::from("\x1b[200~");
    for (index, path) in images.iter().enumerate() {
        if path.chars().any(char::is_control) || (path.contains('\'') && path.contains('"')) {
            return Err(RoadError::other(
                "Rename the image or project before pasting",
            ));
        }
        if index > 0 {
            paste.push('\n');
        }
        let quote = if path.contains('\'') { '"' } else { '\'' };
        paste.push(quote);
        paste.push_str(path);
        paste.push(quote);
    }
    paste.push_str("\x1b[201~");
    let (local, bridge) = UnixStream::pair()?;
    local.set_read_timeout(Some(Duration::from_secs(10)))?;
    local.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut child = target
        .hc_command()
        .arg("connect")
        .stdin(OwnedFd::from(bridge.try_clone()?))
        .stdout(OwnedFd::from(bridge))
        .spawn()?;
    let outcome = (|| {
        let mut stream = BufReader::new(local);
        let channel = attach(&mut stream, &address, info)?;
        frame(stream.get_mut(), channel, AUTOMATIC_INPUT, paste.as_bytes())?;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(150));
            let screen = target.hc_call(&["read", "--json", &address], Duration::from_secs(5))?;
            if image_draft(screen["text"].as_str().unwrap_or(""), images.len()) {
                return Ok(());
            }
        }
        Err(RoadError::other(
            "Claude Code did not confirm the pasted images",
        ))
    })();
    let _ = child.kill();
    let _ = child.wait();
    outcome
}

#[cfg(test)]
mod tests {
    use super::image_draft;

    #[test]
    fn verifies_only_the_complete_image_draft_in_the_current_input() {
        assert!(image_draft(
            "❯\u{a0}[Image #1] [Image\n #2]\n────\nstatus",
            2
        ));
        assert!(!image_draft("❯ [Image #1]\n────", 2));
        assert!(!image_draft("❯ [Image #1]\n────\n❯ /tmp/demo.png\n────", 1));
        assert!(!image_draft("❯ [Image #1] more text\n────", 1));
        assert!(!image_draft("❯ [Image #1]─extra\n────", 1));
        assert!(!image_draft("❯ [Image #1]", 1));
    }
}
