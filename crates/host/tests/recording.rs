//! 录像：世界开着录像跑一段，在设定里关掉后这一卷收好、列在录像里，开关随存档保存；
//! 删除只认录完的卷。收起的这一卷和页面当时收到的消息放进 target/tmp/recording-sample，
//! 由 scripts/tests/replay-reel.test.mjs 用重演画面共用的读法核对：名册一份不差。
//! 有一个人一开局就快渴死了：他的身体每拍都在变，录像里身体是拆开记的（b），也要读回一份不差。
//! 世界进程被强行结束时来不及收尾的那一卷，下次打开世界时补上收尾。
use crate::support::*;
use serde_json::{json, Value};
use std::{cell::Cell, fs, path::Path};

#[test]
fn a_running_world_is_recorded_until_the_switch_is_turned_off() {
    let mut town = Town::new();
    town.args = map_args(MAP_2D);
    let mut ws = town.start();
    let thirsty = join_id(&mut ws, "tpl_a");
    join_id(&mut ws, "tpl_b");
    let world_id = reply(&mut ws, json!({"type":"get_population"}), "population")["population"]
        ["world_id"]
        .clone();
    let parched = reply(
        &mut ws,
        json!({"type":"set_resident_body","request_id":"parched","world_id":world_id,
            "resident_id":thirsty,"values":{"water":1,"fullness":1}}),
        "agent_saved",
    );
    assert_eq!(parched["ok"], true, "{parched}");
    send(
        &mut ws,
        json!({"type":"set_speed","request_id":"go","speed":20}),
    );
    let rosters = Cell::new(0);
    let mut received = received_until(&mut ws, |m| {
        rosters.set(rosters.get() + usize::from(m["type"] == "roster"));
        rosters.get() >= 30
    });
    send(
        &mut ws,
        json!({"type":"set_recording","request_id":"off","world_id":world_id,"enabled":false}),
    );
    received.extend(received_until(&mut ws, |m| {
        m["type"] == "world_settings_saved"
    }));
    assert_eq!(received.last().unwrap()["ok"], true);
    town.saved(|v| v["world_settings"]["recording"] == false);

    let list = reply(&mut ws, json!({"type":"get_recordings"}), "recordings");
    assert!(list.get("live").is_none(), "{list}");
    let reels = list["reels"].as_array().unwrap();
    assert_eq!(reels.len(), 1, "{list}");
    assert!(reels[0]["ended_at"].is_u64(), "{list}");
    let reel = reels[0]["id"].as_str().unwrap().to_owned();
    let recordings = town.save().with_file_name("recordings");
    assert!(
        reel_lines(&recordings.join(&reel))
            .iter()
            .any(|line| line["d"].get("b").is_some()),
        "快渴死的人身体在变，录像里该有拆开记的身体"
    );
    hand_to_reader_test(&recordings.join(&reel), &received);

    let on = reply(
        &mut ws,
        json!({"type":"set_recording","request_id":"on","world_id":world_id,"enabled":true}),
        "world_settings_saved",
    );
    assert_eq!(on["ok"], true, "{on}");
    let live = reply(&mut ws, json!({"type":"get_recordings"}), "recordings")["live"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(live, reel);
    for (target, ok) in [
        (live.as_str(), false),
        ("../state", false),
        ("maps", false),
        (reel.as_str(), true),
    ] {
        let receipt = reply(
            &mut ws,
            json!({"type":"delete_recording","request_id":"del","world_id":world_id,"reel":target}),
            "world_settings_saved",
        );
        assert_eq!(receipt["ok"], ok, "{target}: {receipt}");
    }
    assert!(!recordings.join(&reel).exists());
    assert!(recordings.join(&live).join("header.json").is_file());
    assert!(town.save().is_file());
}

#[test]
fn list_skips_invalid_entries_and_keeps_the_live_reel() {
    use host::recording::FORMAT;

    const MAX_SAFE: u64 = 9_007_199_254_740_991;
    let mut town = Town::new();
    let mut ws = town.start();
    let root = town.save().with_file_name("recordings");
    let header = |id: &str, start: u64, format: u32| {
        json!({
            "format":format, "id":id, "world_id":"world",
            "map_hash":"shared", "started_at":start, "ended_at":start, "segments":1
        })
    };
    for (id, start, format) in [
        ("old", 10, 1),
        ("a", 20, FORMAT),
        ("b", 20, FORMAT),
        ("Max-1", MAX_SAFE, FORMAT),
        ("future", 30, FORMAT + 1),
        ("bad_name", 30, FORMAT),
        ("maps", 30, FORMAT),
    ] {
        town.write(
            &format!("state/recordings/{id}/header.json"),
            header(id, start, format),
        );
    }
    for (id, field, value) in [
        ("zero", "segments", 0),
        ("too-late", "started_at", MAX_SAFE + 2),
        ("bad-end", "ended_at", MAX_SAFE + 2),
    ] {
        let mut invalid = header(id, 30, FORMAT);
        invalid[field] = json!(value);
        town.write(&format!("state/recordings/{id}/header.json"), invalid);
    }
    // 冒名的说明比原卷还新，不能挤掉原卷，也不能多列一次。
    let copy = header("old", 30, FORMAT);
    town.write("state/recordings/copy/header.json", copy.clone());
    fs::create_dir(root.join("missing")).unwrap();
    fs::create_dir(root.join("broken")).unwrap();
    fs::write(root.join("broken/header.json"), b"{").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        // 两个链接的目标都能读，卷号也和链接所在的卷目录名相符。
        town.write("outside/header.json", header("linked-dir", 40, FORMAT));
        symlink(town.dir.join("outside"), root.join("linked-dir")).unwrap();
        town.write("outside/other.json", header("linked-file", 50, FORMAT));
        fs::create_dir(root.join("linked-file")).unwrap();
        symlink(
            town.dir.join("outside/other.json"),
            root.join("linked-file/header.json"),
        )
        .unwrap();
    }

    let list = reply(&mut ws, json!({"type":"get_recordings"}), "recordings");
    let live = list["live"].as_str().unwrap();
    let reels = list["reels"].as_array().unwrap();
    let ids: Vec<_> = reels.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["Max-1", live, "b", "a", "old"], "{list}");
    assert!(reels[1].get("ended_at").is_none(), "{list}");
    assert_eq!(reels[4]["started_at"], 10);

    assert_eq!(fs::read(root.join("broken/header.json")).unwrap(), b"{");
    assert_eq!(read_json(&root.join("copy/header.json")), copy);
    assert_eq!(fs::read_dir(root.join("missing")).unwrap().count(), 0);
    #[cfg(unix)]
    {
        assert!(root.join("linked-dir").is_symlink());
        assert!(root.join("linked-file/header.json").is_symlink());
    }
}

/// 世界进程被强行结束（崩溃、断电、手机上在后台被系统杀掉）时，那一卷没写结束时刻，最后一段没压，
/// 最后一行可能只写了一半。下次打开世界时补上：结束时刻按最后一行算，时间范围从名册里找回，
/// 那一段丢掉写了一半的行再压好；列表里不再像还在录。
#[test]
fn a_reel_cut_off_by_a_crash_is_sealed_when_the_world_opens_again() {
    let mut town = Town::new();
    town.args = map_args(MAP_2D);
    let mut ws = town.start();
    join_id(&mut ws, "tpl_a");
    let cut = reply(&mut ws, json!({"type":"get_recordings"}), "recordings")["live"]
        .as_str()
        .unwrap()
        .to_owned();
    send(
        &mut ws,
        json!({"type":"set_speed","request_id":"go","speed":20}),
    );
    // 跑过几秒，缓冲里的行已经写进文件（最多攒 1 秒）
    through_rosters(&mut ws, 30);
    town.kill();
    drop(ws);
    let reel = town.save().with_file_name("recordings").join(&cut);
    let plain = reel.join("000.jsonl");
    let mut tail = fs::OpenOptions::new().append(true).open(&plain).unwrap();
    std::io::Write::write_all(&mut tail, br#"{"t":999999,"m":{"type":"ev"#).unwrap();
    drop(tail);

    let mut ws = town.start();
    let list = reply(&mut ws, json!({"type":"get_recordings"}), "recordings");
    let sealed = list["reels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == cut.as_str())
        .unwrap_or_else(|| panic!("{list}"))
        .clone();
    assert_ne!(list["live"], sealed["id"], "{list}");
    for clock in ["from_clock", "to_clock"] {
        assert!(
            sealed[clock].as_str().is_some_and(|c| !c.is_empty()),
            "{sealed}"
        );
    }
    assert!(!plain.exists() && reel.join("000.jsonl.gz").is_file());
    let mut text = String::new();
    std::io::Read::read_to_string(
        &mut flate2::read::GzDecoder::new(fs::File::open(reel.join("000.jsonl.gz")).unwrap()),
        &mut text,
    )
    .unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).expect("压好的段里每一行都完整"))
        .collect();
    let header = read_json(&reel.join("header.json"));
    assert_eq!(
        header["ended_at"].as_u64().unwrap() - header["started_at"].as_u64().unwrap(),
        lines.last().unwrap()["t"].as_u64().unwrap(),
        "{header}"
    );
    assert_eq!(sealed["ended_at"], header["ended_at"]);
}

#[test]
fn recovery_keeps_damaged_reels_and_their_maps() {
    let town = Town::empty();
    let root = town.dir.join("recordings");
    for id in ["middle", "duplicate", "split", "gap", "other"] {
        town.write(
            &format!("recordings/{id}/header.json"),
            json!({
                "format":host::recording::FORMAT, "id":id, "world_id":"world",
                "map_hash":"shared", "started_at":10, "segments":1
            }),
        );
    }
    let plain = root.join("middle/000.jsonl");
    let damaged = b"{\"t\":1,\"k\":{}}\n{bad}\n{\"t\":3,\"d\":{}}\n";
    fs::write(&plain, damaged).unwrap();
    let duplicate = root.join("duplicate/000.jsonl");
    let intact = b"{\"t\":4,\"k\":{}}\n";
    fs::write(&duplicate, intact).unwrap();
    fs::write(root.join("duplicate/000.jsonl.gz"), b"bad").unwrap();
    let split = root.join("split/000.jsonl");
    let partial = b"{\"t\":1,\"k\":{}}\n{\"t\":2";
    fs::write(&split, partial).unwrap();
    fs::write(root.join("split/001.jsonl"), intact).unwrap();
    fs::write(root.join("gap/000.jsonl"), intact).unwrap();
    fs::write(root.join("gap/002.jsonl"), intact).unwrap();
    host::recording::seal_unfinished(&town.dir);
    assert_eq!(fs::read(plain).unwrap(), damaged);
    assert_eq!(fs::read(duplicate).unwrap(), intact);
    assert_eq!(fs::read(split).unwrap(), partial);
    assert!(read_json(&root.join("gap/header.json"))["ended_at"].is_null());
    // 其余卷的说明暂时读不出时，删除一卷不能把共用的地图也删掉。
    fs::create_dir(root.join("maps")).unwrap();
    let map = root.join("maps/shared.json.gz");
    fs::write(&map, b"saved map").unwrap();
    for id in ["middle", "duplicate", "split", "gap"] {
        fs::write(root.join(id).join("header.json"), b"{").unwrap();
    }
    host::recording::delete(&town.dir, "other").unwrap();
    assert!(map.exists());
}

/// 这一卷的每一行（段文件压没压都认）。
fn reel_lines(reel: &Path) -> Vec<Value> {
    let mut lines = Vec::new();
    for entry in fs::read_dir(reel).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let text = if name.ends_with(".jsonl.gz") {
            let mut out = String::new();
            std::io::Read::read_to_string(
                &mut flate2::read::GzDecoder::new(fs::File::open(&path).unwrap()),
                &mut out,
            )
            .unwrap();
            out
        } else if name.ends_with(".jsonl") {
            fs::read_to_string(&path).unwrap()
        } else {
            continue;
        };
        lines.extend(text.lines().filter_map(|l| serde_json::from_str(l).ok()));
    }
    lines
}

/// 这一卷和页面收到的消息（一行一条）放进 target/tmp/recording-sample。
fn hand_to_reader_test(reel: &Path, received: &[Value]) {
    let sample = Path::new(env!("CARGO_TARGET_TMPDIR")).join("recording-sample");
    let _ = fs::remove_dir_all(&sample);
    fs::create_dir_all(sample.join("reel")).unwrap();
    for entry in fs::read_dir(reel).unwrap() {
        let path = entry.unwrap().path();
        fs::copy(&path, sample.join("reel").join(path.file_name().unwrap())).unwrap();
    }
    let lines: Vec<String> = received.iter().map(Value::to_string).collect();
    fs::write(sample.join("received.jsonl"), lines.join("\n") + "\n").unwrap();
}
