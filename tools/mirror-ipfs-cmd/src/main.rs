use std::collections::HashMap;
use std::fs;
use std::time::Instant;

fn main() {
    let started = Instant::now();
    let pastebin_dir = "/mnt/data1/spool/uucp/pastebin";

    println!("[1/4] Scanning pastes for IPFS CIDs...");
    let entries: Vec<_> = fs::read_dir(pastebin_dir)
        .expect("pastebin dir")
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name().to_string_lossy();
            name.ends_with(".txt") && !name.ends_with(".dasl.txt") && !name.starts_with(".#")
        })
        .collect();
    println!("    Found {} paste files", entries.len());

    let mut cid_counts: HashMap<String, usize> = HashMap::new();
    for (i, entry) in entries.iter().enumerate() {
        if i % 2000 == 0 {
            print!("    {}/{}\r", i, entries.len());
            let _ = std::io::Write::flush(&mut std::io::stdout());
        }
        let path = entry.path();
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        for line in content.lines() {
            if let Some(cid) = line.strip_prefix("IPFS:") {
                let cid = cid.trim().to_string();
                if cid.starts_with("Qm") && cid.len() > 5 {
                    *cid_counts.entry(cid).or_insert(0) += 1;
                }
                break;
            }
        }
    }
    println!();
    println!("    Unique IPFS CIDs: {}", cid_counts.len());
    let total_refs: usize = cid_counts.values().sum();
    println!("    Total paste references: {}", total_refs);

    println!("\n[2/4] Checking existing blocks...");
    let mut need_mirror: Vec<String> = Vec::new();
    for cid in cid_counts.keys() {
        if !block_exists(cid) {
            need_mirror.push(cid.clone());
        }
    }
    println!("    Already local: {}", cid_counts.len() - need_mirror.len());
    println!("    Need mirroring: {}", need_mirror.len());

    if need_mirror.is_empty() {
        println!("\nAll referenced CIDs already have local blocks.");
        return;
    }

    println!("\n[3/4] Mirroring {} CIDs from gateways...", need_mirror.len());
    let mut mirrored = 0;
    let mut errors = Vec::new();

    for (i, cid) in need_mirror.iter().enumerate() {
        if i % 50 == 0 {
            print!("    {}/{}\r", i, need_mirror.len());
            let _ = std::io::Write::flush(&mut std::io::stdout());
        }
        match fetch_and_store(cid) {
            Ok(true) => {
                mirrored += 1;
            }
            Ok(false) => {
                mirrored += 1;
            }
            Err(e) => {
                errors.push(format!("{}: {}", cid, e));
            }
        }
    }
    println!();
    println!("    Mirrored: {}/{}", mirrored, need_mirror.len());
    if !errors.is_empty() {
        println!("    Errors ({}):", errors.len());
        for e in &errors[..errors.len().min(10)] {
            println!("      - {}", e);
        }
        if errors.len() > 10 {
            println!("      ... and {} more", errors.len() - 10);
        }
    }

    println!("\n[4/4] Verification...");
    let mut all_verified = 0;
    let mut corrupt = 0;
    let mut missing = 0;
    for cid in cid_counts.keys() {
        if !block_exists(cid) {
            missing += 1;
            println!("    MISSING: {}", cid);
        } else if verify_block(cid) {
            all_verified += 1;
        } else {
            corrupt += 1;
            println!("    CORRUPT: {}", cid);
        }
    }

    println!("\nDone in {:.1}s", started.elapsed().as_secs_f64());
    println!("\n=== Summary ===");
    println!("Pastes: {}", entries.len());
    println!("IPFS refs: {}", total_refs);
    println!("Unique CIDs: {}", cid_counts.len());
    println!("Local: {}", cid_counts.len() - missing);
    println!("Verified: {}", all_verified);
    println!("Missing: {}", missing);
    println!("Corrupt: {}", corrupt);
}

fn repo_root() -> Option<std::path::PathBuf> {
    std::env::var("IPFS_PATH")
        .ok()
        .or_else(|| Some("/mnt/data3/kant/ipfs".to_string()))
        .map(|s| std::path::PathBuf::from(s))
}

fn block_path(cid: &str) -> std::path::PathBuf {
    let hash = &cid[2..];
    let key = data_encoding::BASE32_NOPAD.encode(hash.as_bytes());
    let shard = &key[key.len() - 2..];
    repo_root().unwrap().join("blocks").join(shard).join(format!("{}.data", cid))
}

fn block_exists(cid: &str) -> bool {
    block_path(cid).exists()
}

fn verify_block(cid: &str) -> bool {
    let path = block_path(cid);
    if !path.exists() {
        return false;
    }
    let data = match fs::read(&path) {
        Ok(d) => d,
        Err(_) => return false,
    };
    let hash = sha2::Sha256::digest(&data);
    let expected = &cid[2..];
    hash.to_string() == expected
}

fn fetch_and_store(cid: &str) -> Result<bool, String> {
    let gateways = [
        "https://ipfs.io",
        "https://dweb.link",
        "https://gateway.pinata.cloud",
    ];

    for gw in &gateways {
        let url = format!("{}/ipfs/{}?format=raw", gw, cid);
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .user_agent("kant-mirror/0.1")
            .build()
            .map_err(|e| format!("client: {}", e))?;
        let resp = match client.get(&url).send() {
            Ok(r) => r,
            Err(e) => continue,
        };
        if !resp.status().is_success() {
            continue;
        }
        let data = match resp.bytes() {
            Ok(b) => b,
            Err(_) => continue,
        };
        if data.len() > 16 * 1024 * 1024 {
            continue;
        }

        let hash = sha2::Sha256::digest(&data);
        let expected = &cid[2..];
        if hash.to_string() != expected {
            continue;
        }

        let path = block_path(cid);
        fs::create_dir_all(path.parent().unwrap())
            .map_err(|e| format!("mkdir: {}", e))?;
        fs::write(&path, &data)
            .map_err(|e| format!("write: {}", e))?;
        return Ok(true);
    }

    Err("no gateway returned the block".to_string())
}
