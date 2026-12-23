//! Choix du spotifyd à piloter.
//!
//! - **Hôte** : si un spotifyd tourne déjà sur la machine (sa découverte Spotify Connect répond sur
//!   `127.0.0.1:4070`, port fixé dans sa configuration), l'app le pilote par MPRIS via le bus D-Bus filtré
//!   de lapp (permission `mpris`). Rien n'est lancé.
//! - **Intégré** : sinon, l'app lance son propre spotifyd (`/app/assets/bin/spotifyd`) avec un bus D-Bus
//!   privé dans le `/tmp` du bac à sable, et le pilote par ce bus. Les deux processus s'arrêtent avec l'app
//!   (PR_SET_PDEATHSIG).
//!
//! La découverte passe par le réseau local (le bac à sable partage l'espace de noms réseau de l'hôte avec
//! les permissions `network`/`gpu`) : le spotifyd de l'hôte est vu même si l'app est dans un bac à sable.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Port de découverte du spotifyd de l'hôte (configuration `zeroconf_port`).
pub const HOST_PORT: u16 = 4070;
/// Port de découverte du spotifyd intégré (différent, pour ne pas se confondre avec celui de l'hôte).
pub const OWN_PORT: u16 = 4071;
/// Nom de l'appareil Spotify Connect du spotifyd intégré.
pub const OWN_NAME: &str = "Téléphone (app Spotify)";

pub enum Mode {
    /// spotifyd de l'hôte, nom d'appareil annoncé.
    Host(String),
    /// spotifyd intégré, lancé par l'app.
    Own(OwnDaemon),
    /// spotifyd intégré impossible à lancer.
    Failed(String),
    /// Captures d'écran (`--demo`).
    Demo,
}

impl Mode {
    /// Adresse du bus D-Bus à utiliser (`None` = bus de la session fourni par lapp).
    pub fn bus(&self) -> Option<String> {
        match self {
            Mode::Own(d) => Some(d.bus.clone()),
            _ => None,
        }
    }

    /// Nom de l'appareil à choisir dans Spotify Connect.
    pub fn device(&self) -> &str {
        match self {
            Mode::Host(n) => n,
            _ => OWN_NAME,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Mode::Host(_) => "spotifyd de l'hôte",
            Mode::Own(_) => "spotifyd intégré",
            Mode::Failed(_) => "spotifyd intégré (erreur)",
            Mode::Demo => "démo",
        }
    }
}

/// Interroge la découverte Spotify Connect (`GET /?action=getInfo`) ; renvoie le nom de l'appareil.
pub fn probe(port: u16) -> Option<String> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(400)).ok()?;
    s.set_read_timeout(Some(Duration::from_millis(1200))).ok()?;
    s.write_all(b"GET /?action=getInfo HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").ok()?;
    let mut buf = Vec::new();
    let _ = s.take(64 * 1024).read_to_end(&mut buf);
    let body = String::from_utf8_lossy(&buf);
    let key = "\"remoteName\":\"";
    let start = body.find(key)? + key.len();
    let end = body[start..].find('"')? + start;
    Some(body[start..end].to_string())
}

/// Cherche le spotifyd de l'hôte. La boucle de l'hôte relance spotifyd 10 s après un arrêt : on réessaie
/// un peu avant de conclure qu'il n'y en a pas.
pub fn find_host() -> Option<String> {
    let until = Instant::now() + Duration::from_millis(2000);
    loop {
        if let Some(n) = probe(HOST_PORT) {
            return Some(n);
        }
        if Instant::now() > until {
            return None;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// spotifyd intégré et son bus D-Bus privé.
pub struct OwnDaemon {
    pub bus: String,
    children: Vec<Child>,
}

impl Drop for OwnDaemon {
    fn drop(&mut self) {
        for c in self.children.iter_mut().rev() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn die_with_parent(cmd: &mut Command) {
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
}

fn app_dir() -> PathBuf {
    lapp_sdk::app_dir()
}

fn data_dir() -> PathBuf {
    lapp_sdk::data_dir()
}

fn log_file(name: &str) -> Stdio {
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data_dir().join(name))
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null())
}

fn config(cache: &Path) -> String {
    format!(
        "[global]\n\
         # généré par l'app Spotify (lapp) à chaque lancement\n\
         device_name = \"{OWN_NAME}\"\n\
         device_type = \"smartphone\"\n\
         backend = \"pulseaudio\"\n\
         bitrate = 320\n\
         volume_controller = \"softvol\"\n\
         initial_volume = 80\n\
         use_mpris = true\n\
         zeroconf_port = {OWN_PORT}\n\
         cache_path = \"{}\"\n\
         max_cache_size = 500000000\n",
        cache.display()
    )
}

/// Lance le bus D-Bus privé puis spotifyd.
pub fn start_own() -> Result<OwnDaemon, String> {
    let bin = app_dir().join("assets/bin/spotifyd");
    if !bin.exists() {
        return Err(format!("{} introuvable", bin.display()));
    }
    let data = data_dir();
    let cache = data.join("cache");
    fs::create_dir_all(&cache).map_err(|e| format!("{} : {e}", cache.display()))?;
    let conf = data.join("spotifyd.conf");
    fs::write(&conf, config(&cache)).map_err(|e| format!("{} : {e}", conf.display()))?;

    // bus privé : /tmp est propre au bac à sable
    let sock = PathBuf::from(format!("/tmp/lapp-spotify-{}.bus", std::process::id()));
    let _ = fs::remove_file(&sock);
    let bus = format!("unix:path={}", sock.display());
    let mut d = Command::new("dbus-daemon");
    d.args(["--session", "--nofork", "--nopidfile"])
        .arg(format!("--address={bus}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log_file("dbus.log"));
    die_with_parent(&mut d);
    let dbus = d.spawn().map_err(|e| format!("dbus-daemon : {e}"))?;
    let mut own = OwnDaemon { bus: bus.clone(), children: vec![dbus] };
    let t0 = Instant::now();
    while !sock.exists() {
        if t0.elapsed() > Duration::from_secs(3) {
            return Err("le bus D-Bus privé ne démarre pas (voir /data/dbus.log)".into());
        }
        std::thread::sleep(Duration::from_millis(30));
    }

    let mut s = Command::new(&bin);
    s.arg("--no-daemon")
        .arg("--config-path")
        .arg(&conf)
        .env("DBUS_SESSION_BUS_ADDRESS", &bus)
        .env("HOME", &data)
        .env("TMPDIR", "/tmp")
        .stdin(Stdio::null())
        .stdout(log_file("spotifyd.log"))
        .stderr(log_file("spotifyd.log"));
    die_with_parent(&mut s);
    let child = s.spawn().map_err(|e| format!("spotifyd : {e}"))?;
    own.children.push(child);

    // vérifie qu'il démarre (bibliothèques, configuration) : il doit répondre à la découverte
    let t0 = Instant::now();
    loop {
        if probe(OWN_PORT).is_some() {
            return Ok(own);
        }
        if let Some(c) = own.children.last_mut() {
            if let Ok(Some(st)) = c.try_wait() {
                return Err(format!("spotifyd s'est arrêté ({st}), voir /data/spotifyd.log"));
            }
        }
        if t0.elapsed() > Duration::from_secs(8) {
            // il tourne mais la découverte ne répond pas encore : on continue quand même
            return Ok(own);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Choisit le mode : spotifyd de l'hôte s'il répond, sinon le spotifyd intégré.
pub fn choose() -> Mode {
    if lapp_sdk::arg_flag("--own") {
        // forcer le spotifyd intégré (tests)
    } else if let Some(name) = find_host() {
        return Mode::Host(name);
    }
    match start_own() {
        Ok(d) => Mode::Own(d),
        Err(e) => Mode::Failed(e),
    }
}
