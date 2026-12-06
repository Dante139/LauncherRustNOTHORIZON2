use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::{fs, thread};

pub type Log = Arc<dyn Fn(String) + Send + Sync>;

// ───────────────────────── Налаштування ─────────────────────────

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub enum Loader {
    #[default]
    Vanilla,
    Fabric,
    Quilt,
    Forge,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub username: String,
    pub mc_version: String,
    pub loader: Loader,
    pub ram_mb: u32,
    pub low_mem: bool,
    pub perf_mods: bool,
    pub show_snap: bool,
    pub java_path: String,
    pub extra_jvm: String,
    pub server: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            username: "Player".into(),
            mc_version: "1.20.1".into(),
            loader: Loader::Vanilla,
            ram_mb: 1024,
            low_mem: true,
            perf_mods: true,
            show_snap: false,
            java_path: String::new(),
            extra_jvm: String::new(),
            server: String::new(),
        }
    }
}

pub fn root_dir() -> PathBuf {
    directories::ProjectDirs::from("", "", "Kubyk")
        .map(|d| d.data_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".kubyk"))
}

impl Settings {
    fn path() -> PathBuf {
        root_dir().join("settings.json")
    }
    pub fn load() -> Self {
        fs::read(Self::path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
    pub fn save(&self) {
        let _ = fs::create_dir_all(root_dir());
        let _ = fs::write(Self::path(), serde_json::to_vec_pretty(self).unwrap_or_default());
    }
}

// ───────────────────────── HTTP ─────────────────────────

fn client() -> &'static reqwest::blocking::Client {
    static C: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .user_agent("KubykLauncher/0.1")
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .expect("http client")
    })
}

pub fn get_json(url: &str) -> Result<Value> {
    Ok(client().get(url).send()?.error_for_status()?.json()?)
}

pub fn download(url: &str, dest: &Path) -> Result<()> {
    if let Some(p) = dest.parent() {
        fs::create_dir_all(p)?;
    }
    let mut t = dest.as_os_str().to_owned();
    t.push(".part");
    let tmp = PathBuf::from(t);
    let mut last = None;
    for _ in 0..3 {
        let r = (|| -> Result<()> {
            let mut resp = client().get(url).send()?.error_for_status()?;
            let mut f = fs::File::create(&tmp)?;
            std::io::copy(&mut resp, &mut f)?;
            fs::rename(&tmp, dest)?;
            Ok(())
        })();
        match r {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap()).with_context(|| format!("завантаження {url}"))
}

pub struct Job {
    pub url: String,
    pub dest: PathBuf,
    pub size: Option<u64>,
}

fn already_ok(j: &Job) -> bool {
    fs::metadata(&j.dest)
        .map(|m| j.size.map_or(true, |s| m.len() == s))
        .unwrap_or(false)
}

/// Паралельне завантаження (12 потоків), пропускає вже наявні файли.
pub fn download_all(jobs: Vec<Job>, log: &Log, label: &str) -> Result<()> {
    let jobs: Vec<Job> = jobs
        .into_iter()
        .filter(|j| !j.url.is_empty() && !already_ok(j))
        .collect();
    let total = jobs.len();
    if total == 0 {
        return Ok(());
    }
    log(format!("{label}: {total} файлів…"));
    let queue = Arc::new(Mutex::new(jobs));
    let done = Arc::new(AtomicUsize::new(0));
    let errs = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut hs = vec![];
    for _ in 0..12.min(total) {
        let (q, d, e, l) = (queue.clone(), done.clone(), errs.clone(), log.clone());
        hs.push(thread::spawn(move || loop {
            let job = q.lock().unwrap().pop();
            let Some(job) = job else { break };
            if let Err(er) = download(&job.url, &job.dest) {
                e.lock().unwrap().push(format!("{er:#}"));
            }
            let n = d.fetch_add(1, Ordering::SeqCst) + 1;
            if n % 400 == 0 {
                l(format!("  {n}/{total}"));
            }
        }));
    }
    for h in hs {
        let _ = h.join();
    }
    let e = errs.lock().unwrap();
    if !e.is_empty() {
        return Err(anyhow!("{} помилок завантаження, перша: {}", e.len(), e[0]));
    }
    Ok(())
}

// ───────────────────────── Версії ─────────────────────────

#[derive(Clone)]
pub struct McVersion {
    pub id: String,
    pub kind: String,
    pub url: String,
}

pub fn mc_versions() -> Result<Vec<McVersion>> {
    let m = get_json("https://piston-meta.mojang.com/mc/game/version_manifest_v2.json")?;
    Ok(m["versions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            Some(McVersion {
                id: v["id"].as_str()?.into(),
                kind: v["type"].as_str()?.into(),
                url: v["url"].as_str()?.into(),
            })
        })
        .collect())
}

// ───────────────────────── Правила / бібліотеки ─────────────────────────

fn os_name() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    }
}

fn os_match(os: &Value) -> bool {
    if let Some(n) = os["name"].as_str() {
        if n != os_name() {
            return false;
        }
    }
    if let Some(a) = os["arch"].as_str() {
        if a == "x86" && !cfg!(target_arch = "x86") {
            return false;
        }
    }
    true
}

fn rules_ok(rules: Option<&Value>) -> bool {
    let Some(r) = rules.and_then(|r| r.as_array()) else {
        return true;
    };
    let mut allow = false;
    for rule in r {
        let act = rule["action"].as_str() == Some("allow");
        let mut m = true;
        if let Some(os) = rule.get("os") {
            m &= os_match(os);
        }
        // жодні "features" (demo, custom resolution…) не вмикаємо
        if let Some(f) = rule.get("features").and_then(|f| f.as_object()) {
            if f.values().any(|v| v.as_bool().unwrap_or(false)) {
                m = false;
            }
        }
        if m {
            allow = act;
        }
    }
    allow
}

fn maven_path(name: &str) -> String {
    let (n, ext) = name.split_once('@').unwrap_or((name, "jar"));
    let p: Vec<&str> = n.split(':').collect();
    if p.len() < 3 {
        return name.to_string();
    }
    let cls = p.get(3).map(|c| format!("-{c}")).unwrap_or_default();
    format!("{}/{}/{}/{}-{}{}.{}", p[0].replace('.', "/"), p[1], p[2], p[1], p[2], cls, ext)
}

struct Lib {
    rel: String,
    url: String,
    size: Option<u64>,
    native: bool,
}

fn collect_libs(v: &Value) -> Vec<Lib> {
    let mut out = vec![];
    let mut seen = HashSet::new();
    for l in v["libraries"].as_array().into_iter().flatten() {
        if !rules_ok(l.get("rules")) {
            continue;
        }
        let name = l["name"].as_str().unwrap_or("");
        // старі нативи (≤1.18)
        if let Some(n) = l["natives"][os_name()].as_str() {
            let cls = n.replace("${arch}", if cfg!(target_pointer_width = "64") { "64" } else { "32" });
            let a = &l["downloads"]["classifiers"][cls.as_str()];
            if let Some(path) = a["path"].as_str() {
                out.push(Lib {
                    rel: path.into(),
                    url: a["url"].as_str().unwrap_or("").into(),
                    size: a["size"].as_u64(),
                    native: true,
                });
            }
        }
        let parts: Vec<&str> = name.split(':').collect();
        let key = format!(
            "{}:{}:{}",
            parts.first().unwrap_or(&""),
            parts.get(1).unwrap_or(&""),
            parts.get(3).unwrap_or(&"")
        );
        if !seen.insert(key) {
            continue;
        }
        let a = &l["downloads"]["artifact"];
        if let Some(path) = a["path"].as_str() {
            out.push(Lib {
                rel: path.into(),
                url: a["url"].as_str().unwrap_or("").into(),
                size: a["size"].as_u64(),
                native: false,
            });
        } else if !name.is_empty() {
            let base = l["url"].as_str().unwrap_or("https://libraries.minecraft.net/");
            let base = if base.ends_with('/') { base.to_string() } else { format!("{base}/") };
            let rel = maven_path(name);
            out.push(Lib { url: format!("{base}{rel}"), rel, size: None, native: false });
        }
    }
    out
}

fn extract_natives(jar: &Path, dir: &Path) -> Result<()> {
    let mut z = zip::ZipArchive::new(fs::File::open(jar)?)?;
    for i in 0..z.len() {
        let mut f = z.by_index(i)?;
        if f.is_dir() || f.name().starts_with("META-INF") {
            continue;
        }
        if let Some(n) = Path::new(f.name()).file_name() {
            let mut o = fs::File::create(dir.join(n))?;
            std::io::copy(&mut f, &mut o)?;
        }
    }
    Ok(())
}

// ───────────────────────── JSON версій ─────────────────────────

fn load_version(root: &Path, id: &str) -> Result<Value> {
    let p = root.join("versions").join(id).join(format!("{id}.json"));
    let mut v: Value = serde_json::from_slice(&fs::read(&p).with_context(|| format!("немає {p:?}"))?)?;
    if let Some(parent) = v["inheritsFrom"].as_str().map(String::from) {
        v = merge(load_version(root, &parent)?, v);
    }
    Ok(v)
}

fn arr(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

fn merge(mut parent: Value, child: Value) -> Value {
    let (Some(po), Some(co)) = (parent.as_object_mut(), child.as_object()) else {
        return child;
    };
    for (k, val) in co {
        match k.as_str() {
            "libraries" => {
                let mut l = arr(val);
                l.extend(arr(po.get("libraries").unwrap_or(&Value::Null)));
                po.insert(k.clone(), Value::Array(l));
            }
            "arguments" => {
                let mut args = po.get("arguments").cloned().unwrap_or(json!({}));
                for sec in ["game", "jvm"] {
                    let mut a = arr(&args[sec]);
                    a.extend(arr(&val[sec]));
                    args[sec] = Value::Array(a);
                }
                po.insert(k.clone(), args);
            }
            _ => {
                po.insert(k.clone(), val.clone());
            }
        }
    }
    parent
}

fn collect_args(v: &Value, key: &str) -> Vec<String> {
    let mut out = vec![];
    for a in v["arguments"][key].as_array().into_iter().flatten() {
        match a {
            Value::String(s) => out.push(s.clone()),
            Value::Object(_) if rules_ok(a.get("rules")) => match &a["value"] {
                Value::String(s) => out.push(s.clone()),
                Value::Array(xs) => out.extend(xs.iter().filter_map(|x| x.as_str().map(String::from))),
                _ => {}
            },
            _ => {}
        }
    }
    out
}

// ───────────────────────── Java ─────────────────────────

fn find_java(dir: &Path) -> Option<PathBuf> {
    let exe = if cfg!(windows) { "javaw.exe" } else { "java" };
    for e in fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find_java(&p) {
                return Some(f);
            }
        } else if p.file_name().and_then(|n| n.to_str()) == Some(exe)
            && p.parent().and_then(|x| x.file_name()).and_then(|n| n.to_str()) == Some("bin")
        {
            return Some(p);
        }
    }
    None
}

/// Свій JRE (Adoptium) для кожної major-версії — без встановлення Java в систему.
fn ensure_java(s: &Settings, root: &Path, major: u32, log: &Log) -> Result<PathBuf> {
    if !s.java_path.trim().is_empty() {
        return Ok(PathBuf::from(s.java_path.trim()));
    }
    let dir = root.join("runtime").join(major.to_string());
    if let Some(j) = find_java(&dir) {
        return Ok(j);
    }
    let os = if cfg!(windows) { "windows" } else if cfg!(target_os = "macos") { "mac" } else { "linux" };
    let arch = if cfg!(target_arch = "aarch64") { "aarch64" } else { "x64" };
    log(format!("Завантажую Java {major} (JRE)…"));
    let url = format!("https://api.adoptium.net/v3/binary/latest/{major}/ga/{os}/{arch}/jre/hotspot/normal/eclipse");
    let arc = root.join("runtime").join(format!("{major}.archive"));
    download(&url, &arc)?;
    fs::create_dir_all(&dir)?;
    if cfg!(windows) {
        zip::ZipArchive::new(fs::File::open(&arc)?)?.extract(&dir)?;
    } else {
        tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(&arc)?)).unpack(&dir)?;
    }
    let _ = fs::remove_file(&arc);
    find_java(&dir).ok_or_else(|| anyhow!("Java не знайдено після розпакування"))
}

fn major_of(v: &Value) -> u32 {
    v["javaVersion"]["majorVersion"].as_u64().unwrap_or(8) as u32
}

// ───────────────────────── Встановлення ─────────────────────────

pub struct Prepared {
    jar_id: String,
    classpath: Vec<PathBuf>,
    asset_id: String,
    game_assets: PathBuf,
    natives: PathBuf,
}

fn fetch_files(root: &Path, id: &str, log: &Log) -> Result<Prepared> {
    let v = load_version(root, id)?;
    let jar_id = v["inheritsFrom"].as_str().unwrap_or(id).to_string();
    let game_dir = root.join("instances").join(id);
    let mut jobs = vec![];

    let jar = root.join("versions").join(&jar_id).join(format!("{jar_id}.jar"));
    let c = &v["downloads"]["client"];
    if !c.is_null() {
        jobs.push(Job {
            url: c["url"].as_str().unwrap_or("").into(),
            dest: jar.clone(),
            size: c["size"].as_u64(),
        });
    }

    let libs = collect_libs(&v);
    let mut cp = vec![];
    for l in &libs {
        let dest = root.join("libraries").join(&l.rel);
        jobs.push(Job { url: l.url.clone(), dest: dest.clone(), size: l.size });
        if !l.native {
            cp.push(dest);
        }
    }

    // assets
    let ai = &v["assetIndex"];
    let asset_id = ai["id"].as_str().unwrap_or("legacy").to_string();
    let idx_path = root.join("assets").join("indexes").join(format!("{asset_id}.json"));
    if !idx_path.exists() {
        download(ai["url"].as_str().ok_or_else(|| anyhow!("немає assetIndex"))?, &idx_path)?;
    }
    let idx: Value = serde_json::from_slice(&fs::read(&idx_path)?)?;
    let objects = idx["objects"].as_object().cloned().unwrap_or_default();
    for (_, o) in &objects {
        if let Some(h) = o["hash"].as_str() {
            let h2 = &h[..2];
            jobs.push(Job {
                url: format!("https://resources.download.minecraft.net/{h2}/{h}"),
                dest: root.join("assets").join("objects").join(h2).join(h),
                size: o["size"].as_u64(),
            });
        }
    }

    download_all(jobs, log, "Завантаження")?;

    let natives = root.join("versions").join(id).join("natives");
    fs::create_dir_all(&natives)?;
    for l in libs.iter().filter(|l| l.native) {
        extract_natives(&root.join("libraries").join(&l.rel), &natives)?;
    }

    let mut game_assets = root.join("assets");
    let is_virtual = idx["virtual"].as_bool().unwrap_or(false);
    let to_res = idx["map_to_resources"].as_bool().unwrap_or(false);
    if is_virtual || to_res {
        game_assets = if to_res { game_dir.join("resources") } else { root.join("assets/virtual/legacy") };
        for (name, o) in &objects {
            if let Some(h) = o["hash"].as_str() {
                let dst = game_assets.join(name);
                if !dst.exists() {
                    if let Some(p) = dst.parent() {
                        fs::create_dir_all(p)?;
                    }
                    let _ = fs::copy(root.join("assets/objects").join(&h[..2]).join(h), &dst);
                }
            }
        }
    }

    cp.push(jar);
    Ok(Prepared { jar_id, classpath: cp, asset_id, game_assets, natives })
}

fn install_vanilla_json(root: &Path, mc: &McVersion) -> Result<()> {
    let jp = root.join("versions").join(&mc.id).join(format!("{}.json", mc.id));
    if !jp.exists() {
        download(&mc.url, &jp)?;
    }
    Ok(())
}

fn install_profile(root: &Path, url: &str) -> Result<String> {
    let text = client().get(url).send()?.error_for_status()?.text()?;
    let v: Value = serde_json::from_str(&text)?;
    let id = v["id"].as_str().ok_or_else(|| anyhow!("профіль без id"))?.to_string();
    let p = root.join("versions").join(&id).join(format!("{id}.json"));
    fs::create_dir_all(p.parent().unwrap())?;
    fs::write(p, text)?;
    Ok(id)
}

fn install_forge(s: &Settings, root: &Path, mc: &McVersion, log: &Log) -> Result<String> {
    let promos = get_json("https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json")?;
    let fv = promos["promos"][format!("{}-recommended", mc.id)]
        .as_str()
        .or_else(|| promos["promos"][format!("{}-latest", mc.id)].as_str())
        .ok_or_else(|| anyhow!("Для {} немає Forge", mc.id))?
        .to_string();

    let find = || -> Option<String> {
        fs::read_dir(root.join("versions")).ok()?.flatten().find_map(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            (n.contains("forge") && n.contains(&fv) && n.contains(&mc.id)).then_some(n)
        })
    };
    if let Some(id) = find() {
        return Ok(id);
    }

    log(format!("Встановлюю Forge {fv}…"));
    fetch_files(root, &mc.id, log)?;
    let vj = load_version(root, &mc.id)?;
    let java = ensure_java(s, root, major_of(&vj), log)?;
    let java = if cfg!(windows) { java.with_file_name("java.exe") } else { java };

    let suffix = if mc.id == "1.7.10" || mc.id == "1.8.9" { format!("-{}", mc.id) } else { String::new() };
    let full = format!("{}-{}{}", mc.id, fv, suffix);
    let inst = root.join("cache").join(format!("forge-{full}-installer.jar"));
    download(
        &format!("https://maven.minecraftforge.net/net/minecraftforge/forge/{full}/forge-{full}-installer.jar"),
        &inst,
    )?;
    let lp = root.join("launcher_profiles.json");
    if !lp.exists() {
        fs::write(&lp, r#"{"profiles":{},"version":3}"#)?;
    }
    let out = hide(Command::new(java))
        .current_dir(root)
        .arg("-jar")
        .arg(&inst)
        .arg("--installClient")
        .arg(root)
        .output()?;
    if !out.status.success() {
        let t = String::from_utf8_lossy(&out.stdout);
        let tail: Vec<&str> = t.lines().rev().take(8).collect();
        return Err(anyhow!("Forge installer впав:\n{}", tail.into_iter().rev().collect::<Vec<_>>().join("\n")));
    }
    find().ok_or_else(|| anyhow!("Forge встановлено, але версію не знайдено"))
}

fn install(s: &Settings, mc: &McVersion, root: &Path, log: &Log) -> Result<String> {
    install_vanilla_json(root, mc)?;
    match s.loader {
        Loader::Vanilla => Ok(mc.id.clone()),
        Loader::Fabric | Loader::Quilt => {
            let (meta, name) = if s.loader == Loader::Fabric {
                ("https://meta.fabricmc.net/v2", "Fabric")
            } else {
                ("https://meta.quiltmc.org/v3", "Quilt")
            };
            let list = get_json(&format!("{meta}/versions/loader/{}", mc.id))?;
            let lv = list[0]["loader"]["version"]
                .as_str()
                .ok_or_else(|| anyhow!("{name} не підтримує {}", mc.id))?
                .to_string();
            log(format!("{name} loader {lv}"));
            install_profile(root, &format!("{meta}/versions/loader/{}/{lv}/profile/json", mc.id))
        }
        Loader::Forge => install_forge(s, root, mc, log),
    }
}

fn install_perf_mods(game_dir: &Path, mc: &str, log: &Log) {
    for slug in ["fabric-api", "sodium", "lithium", "ferrite-core", "modernfix"] {
        let r = (|| -> Result<()> {
            let v: Value = client()
                .get(format!("https://api.modrinth.com/v2/project/{slug}/version"))
                .query(&[("game_versions", format!("[\"{mc}\"]")), ("loaders", "[\"fabric\"]".to_string())])
                .send()?
                .error_for_status()?
                .json()?;
            let files = v[0]["files"].as_array().ok_or_else(|| anyhow!("немає версії для {mc}"))?;
            let f = files.iter().find(|f| f["primary"] == true).or(files.first()).ok_or_else(|| anyhow!("порожньо"))?;
            let name = f["filename"].as_str().ok_or_else(|| anyhow!("?"))?;
            let dest = game_dir.join("mods").join(name);
            if !dest.exists() {
                download(f["url"].as_str().unwrap_or(""), &dest)?;
                log(format!("мод: {name}"));
            }
            Ok(())
        })();
        if let Err(e) = r {
            log(format!("мод {slug}: пропущено ({e})"));
        }
    }
}

// ───────────────────────── Запуск ─────────────────────────

fn offline_uuid(name: &str) -> String {
    let mut h = md5::compute(format!("OfflinePlayer:{name}")).0;
    h[6] = (h[6] & 0x0f) | 0x30;
    h[8] = (h[8] & 0x3f) | 0x80;
    let x: String = h.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &x[0..8], &x[8..12], &x[12..16], &x[16..20], &x[20..32])
}

/// Прапорці JVM. "low" — для ≤1 ГБ: Serial GC, лише C1, малі кеші.
fn jvm_flags(low: bool) -> Vec<String> {
    let f: &[&str] = if low {
        &[
            "-XX:+UseSerialGC",
            "-XX:TieredStopAtLevel=1",
            "-XX:ReservedCodeCacheSize=48m",
            "-XX:MaxMetaspaceSize=160m",
            "-XX:-UsePerfData",
            "-XX:+DisableExplicitGC",
            "-Xss1m",
            "-Xshare:auto",
        ]
    } else {
        &[
            "-XX:+UnlockExperimentalVMOptions",
            "-XX:+UseG1GC",
            "-XX:+ParallelRefProcEnabled",
            "-XX:MaxGCPauseMillis=200",
            "-XX:+DisableExplicitGC",
            "-XX:G1NewSizePercent=30",
            "-XX:G1MaxNewSizePercent=40",
            "-XX:G1HeapRegionSize=8M",
            "-XX:G1ReservePercent=20",
            "-XX:InitiatingHeapOccupancyPercent=15",
        ]
    };
    f.iter().map(|s| s.to_string()).collect()
}

fn hide(mut c: Command) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c
}

fn launch(s: &Settings, root: &Path, id: &str, p: &Prepared, log: &Log) -> Result<std::process::Child> {
    let v = load_version(root, id)?;
    let java = ensure_java(s, root, major_of(&v), log)?;
    let game_dir = root.join("instances").join(id);
    fs::create_dir_all(&game_dir)?;
    let sep = if cfg!(windows) { ";" } else { ":" };
    let cp = p.classpath.iter().map(|x| x.to_string_lossy().to_string()).collect::<Vec<_>>().join(sep);
    let uuid = offline_uuid(&s.username);
    let ps = |x: &Path| x.to_string_lossy().to_string();

    let vars: Vec<(&str, String)> = vec![
        ("auth_player_name", s.username.clone()),
        ("version_name", p.jar_id.clone()),
        ("game_directory", ps(&game_dir)),
        ("assets_root", ps(&root.join("assets"))),
        ("assets_index_name", p.asset_id.clone()),
        ("auth_uuid", uuid.clone()),
        ("auth_access_token", "0".into()),
        ("clientid", "0".into()),
        ("auth_xuid", "0".into()),
        ("user_type", "legacy".into()),
        ("version_type", v["type"].as_str().unwrap_or("release").into()),
        ("user_properties", "{}".into()),
        ("natives_directory", ps(&p.natives)),
        ("launcher_name", "Kubyk".into()),
        ("launcher_version", "0.1".into()),
        ("classpath", cp),
        ("classpath_separator", sep.into()),
        ("library_directory", ps(&root.join("libraries"))),
        ("game_assets", ps(&p.game_assets)),
        ("auth_session", format!("token:0:{uuid}")),
    ];
    let sub = |mut a: String| -> String {
        for (k, val) in &vars {
            a = a.replace(&format!("${{{k}}}"), val);
        }
        a
    };

    let mut jvm = vec![format!("-Xmx{}M", s.ram_mb), format!("-Xms{}M", (s.ram_mb / 2).max(256))];
    jvm.extend(jvm_flags(s.low_mem));
    jvm.extend(s.extra_jvm.split_whitespace().map(String::from));
    let mut vj = collect_args(&v, "jvm");
    if vj.is_empty() {
        vj = vec!["-Djava.library.path=${natives_directory}".into(), "-cp".into(), "${classpath}".into()];
    }
    jvm.extend(vj.into_iter().map(&sub));

    let mut game: Vec<String> = if let Some(m) = v["minecraftArguments"].as_str() {
        m.split_whitespace().map(String::from).collect()
    } else {
        collect_args(&v, "game")
    };
    let srv = s.server.trim();
    if !srv.is_empty() {
        let (h, port) = srv.split_once(':').unwrap_or((srv, "25565"));
        game.extend(["--server".into(), h.into(), "--port".into(), port.into()]);
    }
    let game: Vec<String> = game.into_iter().map(&sub).collect();

    let main = v["mainClass"].as_str().ok_or_else(|| anyhow!("немає mainClass"))?;
    log(format!("Запуск {id} (Java {}, {} МБ)", major_of(&v), s.ram_mb));
    let child = hide(Command::new(java))
        .current_dir(&game_dir)
        .args(&jvm)
        .arg(main)
        .args(&game)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("не вдалося запустити Java")?;
    Ok(child)
}

pub fn run(s: &Settings, mc: &McVersion, log: &Log) -> Result<()> {
    let ok = s.username.len() >= 3
        && s.username.len() <= 16
        && s.username.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !ok {
        return Err(anyhow!("Нік: 3–16 символів, лише латиниця/цифри/_"));
    }
    let root = root_dir();
    fs::create_dir_all(&root)?;
    let id = install(s, mc, &root, log)?;
    let prep = fetch_files(&root, &id, log)?;
    if s.perf_mods && s.loader == Loader::Fabric {
        install_perf_mods(&root.join("instances").join(&id), &mc.id, log);
    }
    let mut child = launch(s, &root, &id, &prep, log)?;
    if let Some(o) = child.stdout.take() {
        let l = log.clone();
        thread::spawn(move || {
            for line in BufReader::new(o).lines().map_while(Result::ok) {
                l(line);
            }
        });
    }
    if let Some(o) = child.stderr.take() {
        let l = log.clone();
        thread::spawn(move || {
            for line in BufReader::new(o).lines().map_while(Result::ok) {
                l(line);
            }
        });
    }
    let st = child.wait()?;
    log(format!("Гру закрито: {st}"));
    Ok(())
}
