//! `leap pair`: gets this computer's SSH key onto the phone and remembers
//! the phone.
//!
//! Denial's sshd takes keys only, so a password can't bootstrap anything.
//! There are two ways in, and leap offers both at once:
//!
//! - From the phone's own terminal: leap serves a tiny script over HTTP and
//!   prints a one-line `curl … | sh` to type on the phone. The script adds
//!   the key and tells leap the account's name. Only the phone's address is
//!   served.
//! - From the phone's install screen (hold a volume key while it starts):
//!   leap waits for fastboot and runs `fastboot flash ssh-key`, as Denial's
//!   manual describes.

use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use leap_client::{DEFAULT_HOST, Target};

use crate::Connection;
use crate::config::Saved;

/// The port leap serves the key script on (another if it's taken).
const PORT: u16 = 7171;

/// `user@host` split; the user part may be missing.
pub fn split(host: &str) -> (Option<&str>, &str) {
    match host.rsplit_once('@') {
        Some((user, address)) => (Some(user), address),
        None => (None, host),
    }
}

/// Whether `address` is a literal IP (as opposed to a name or ssh alias).
pub fn is_ip(address: &str) -> bool {
    address.trim_matches(['[', ']']).parse::<IpAddr>().is_ok()
}

/// TCP reachability, for a quick "is the phone there" before ssh's own
/// slower and vaguer failure.
pub fn open(address: &str, port: u16, timeout: Duration) -> bool {
    let Ok(mut addresses) = (address.trim_matches(['[', ']']), port).to_socket_addrs() else {
        return false;
    };
    addresses.any(|socket| TcpStream::connect_timeout(&socket, timeout).is_ok())
}

/// The address the phone sees this computer at: the source address of the
/// route towards it.
fn local_address_towards(phone: IpAddr) -> Option<IpAddr> {
    let socket = UdpSocket::bind(if phone.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }).ok()?;
    socket.connect(SocketAddr::new(phone, 22)).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// This computer's default gateways: when it has joined the phone's hotspot,
/// the phone is one.
pub fn default_gateways() -> Vec<IpAddr> {
    let mut gateways = Vec::new();
    if cfg!(target_os = "linux") {
        // /proc/net/route: destination 00000000, gateway as little-endian hex.
        if let Ok(table) = std::fs::read_to_string("/proc/net/route") {
            for line in table.lines().skip(1) {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.len() > 2 && fields[1] == "00000000" {
                    if let Ok(raw) = u32::from_str_radix(fields[2], 16) {
                        if raw != 0 {
                            gateways.push(IpAddr::from(raw.to_le_bytes()));
                        }
                    }
                }
            }
        }
    } else if cfg!(target_os = "macos") || cfg!(target_os = "freebsd") {
        if let Some(text) = output("route", &["-n", "get", "default"]) {
            for line in text.lines() {
                if let Some(value) = line.trim().strip_prefix("gateway:") {
                    if let Ok(ip) = value.trim().parse() {
                        gateways.push(ip);
                    }
                }
            }
        }
    } else if cfg!(windows) {
        // "0.0.0.0   0.0.0.0   GATEWAY   INTERFACE   METRIC"
        if let Some(text) = output("route", &["print", "-4", "0.0.0.0"]) {
            for line in text.lines() {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.len() >= 3 && fields[0] == "0.0.0.0" && fields[1] == "0.0.0.0" {
                    if let Ok(ip) = fields[2].parse() {
                        gateways.push(ip);
                    }
                }
            }
        }
    }
    gateways.dedup();
    gateways
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn quiet(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[allow(deprecated)]
fn home() -> Option<PathBuf> {
    std::env::home_dir()
}

fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home().map(|home| home.join(rest)).unwrap_or_else(|| path.into()),
        None => path.into(),
    }
}

/// This computer's key pair: the IdentityFile given with -o, or the usual
/// ~/.ssh/id_*; made with ssh-keygen when there is none.
fn local_key(connection: &Connection) -> Result<(PathBuf, String)> {
    let given = connection.ssh_options.iter().find_map(|option| {
        let (key, value) = option.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case("IdentityFile")
            .then(|| expand(value.trim()))
    });
    let private = match given {
        Some(path) => path,
        None => {
            let ssh = home().context("no home directory for ~/.ssh")?.join(".ssh");
            ["id_ed25519", "id_ecdsa", "id_rsa"]
                .iter()
                .map(|name| ssh.join(name))
                .find(|path| path.with_extension("pub").is_file() || pub_of(path).is_file())
                .unwrap_or_else(|| ssh.join("id_ed25519"))
        }
    };
    let public = pub_of(&private);
    if public.is_file() && !private.exists() {
        // A public key without its private half offers fine and then can't
        // sign: every login fails with "no such identity". Start over.
        eprintln!(
            "leap: {} has no private key next to it; making a new key pair",
            public.display()
        );
        std::fs::remove_file(&public).with_context(|| format!("removing {}", public.display()))?;
    }
    if !public.is_file() {
        if private.exists() {
            bail!(
                "{} has no {}; make it with: ssh-keygen -y -f {} > {}",
                private.display(),
                public.display(),
                private.display(),
                public.display()
            );
        }
        if let Some(dir) = private.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        eprintln!("leap: making an SSH key for this computer: {}", private.display());
        let status = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "leap", "-f"])
            .arg(&private)
            .stdin(Stdio::null())
            .status()
            .context("could not run ssh-keygen (install OpenSSH)")?;
        if !status.success() {
            bail!("ssh-keygen failed");
        }
    }
    let text = std::fs::read_to_string(&public)
        .with_context(|| format!("reading {}", public.display()))?;
    // "type base64 [comment]": keep type and key, so the line is shell-safe.
    let mut fields = text.split_whitespace();
    let (Some(kind), Some(key)) = (fields.next(), fields.next()) else {
        bail!("{} doesn't look like an SSH public key", public.display());
    };
    if !kind.chars().all(|c| c.is_ascii_alphanumeric() || "-@.".contains(c))
        || !key.chars().all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c))
    {
        bail!("{} doesn't look like an SSH public key", public.display());
    }
    Ok((public, format!("{kind} {key} leap")))
}

fn pub_of(private: &Path) -> PathBuf {
    let mut name = private.as_os_str().to_owned();
    name.push(".pub");
    name.into()
}

/// Whether ssh logs in with leap's settings (and so leap's key) alone; on
/// failure, what ssh said.
fn try_log_in(connection: &Connection, host: &str) -> Result<(), String> {
    let mut probe = connection.clone();
    probe.host = Some(host.to_string());
    let Target::Ssh(ssh) = probe.target() else {
        return Ok(());
    };
    let output = ssh
        .command("true")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("could not run ssh: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(last_line(&output.stderr))
}

fn last_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("Warning: Permanently added"))
        .last()
        .unwrap_or("ssh failed")
        .to_string()
}

/// The ssh options minus any IdentityFile: an explicit IdentityFile stops
/// ssh from trying the usual ~/.ssh keys, which may well be what already
/// gets in (the ChromeOS wrapper passes leap's own key that way).
fn plain_options(connection: &Connection) -> Vec<String> {
    connection
        .ssh_options
        .iter()
        .filter(|option| {
            !option
                .split_once('=')
                .is_some_and(|(key, _)| key.trim().eq_ignore_ascii_case("IdentityFile"))
        })
        .cloned()
        .collect()
}

/// A sh script that adds `key` to ~/.ssh/authorized_keys once.
fn append_script(key: &str) -> String {
    format!(
        "set -e; k='{key}'; umask 077; mkdir -p \"$HOME/.ssh\"; \
         touch \"$HOME/.ssh/authorized_keys\"; \
         grep -qxF \"$k\" \"$HOME/.ssh/authorized_keys\" || printf '%s\\n' \"$k\" >> \"$HOME/.ssh/authorized_keys\"; \
         chmod 700 \"$HOME/.ssh\"; chmod 600 \"$HOME/.ssh/authorized_keys\""
    )
}

/// Writes leap's key into authorized_keys through leap's own login. That
/// login can work for a while without it (a short-lived certificate, a key
/// line with an expiry-time, a temporary trick): this makes it last.
fn keep_key(connection: &Connection, host: &str, key: &str) -> Result<(), String> {
    let mut probe = connection.clone();
    probe.host = Some(host.to_string());
    let Target::Ssh(ssh) = probe.target() else {
        return Ok(());
    };
    let output = ssh
        .command(&append_script(key))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .map_err(|error| format!("could not run ssh: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(last_line(&output.stderr))
    }
}

/// Adds `key` to the phone's authorized_keys through ssh as the person
/// already logs in (their keys, agent and ~/.ssh/config; on a terminal ssh
/// may ask for a key's passphrase). Err with what ssh said when that
/// doesn't get in either.
fn add_key_with_existing_login(connection: &Connection, host: &str, key: &str) -> Result<(), String> {
    let script = append_script(key);
    let mut ssh = Command::new(&connection.ssh);
    ssh.args(["-T", "-o", "ConnectTimeout=6"]);
    if !std::io::stdin().is_terminal() {
        ssh.args(["-o", "BatchMode=yes"]);
    }
    if let Some(port) = connection.port {
        ssh.arg("-p").arg(port.to_string());
    }
    for option in plain_options(connection) {
        ssh.arg("-o").arg(option);
    }
    let output = ssh
        .arg("--")
        .arg(host)
        // Through sh, whatever the login shell is (fish on Denial).
        .arg(leap_client::in_sh(&script))
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("could not run ssh: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(last_line(&output.stderr))
    }
}

fn valid_user(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

fn ask(question: &str) -> Option<String> {
    if !std::io::stdin().is_terminal() {
        return None;
    }
    eprint!("{question}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).ok()?;
    let line = line.trim().to_string();
    (!line.is_empty()).then_some(line)
}

/// A random string from an alphabet without look-alikes.
pub fn random(length: usize) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let state = RandomState::new();
    (0..length)
        .map(|i| {
            let mut hasher = state.build_hasher();
            hasher.write_usize(i);
            hasher.write_u128(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|time| time.as_nanos())
                    .unwrap_or(0),
            );
            ALPHABET[(hasher.finish() % ALPHABET.len() as u64) as usize] as char
        })
        .collect()
}

pub fn unreachable_help(address: &str) -> String {
    let ssid = format!("leap-{}", random(4));
    let password = random(10);
    let usb = if cfg!(windows) {
        "  USB: Windows has no driver for the phone's USB network, so use Wi-Fi.\n".to_string()
    } else {
        "  USB: plug it in. The computer gets 10.77.71.1 on a new wired network\n\
         \x20      within a few seconds of the phone starting.\n"
            .to_string()
    };
    format!(
        "can't reach the phone at {address}.\n\
         {usb}\
         \x20 Wi-Fi, easiest: let the phone make a hotspot and join it from this computer.\n\
         \x20      From a computer that reaches the phone:  leap hotspot on\n\
         \x20      Or in a terminal on the phone:\n\
         \x20          nmcli device wifi hotspot ssid {ssid} password {password}\n\
         \x20      Join \"{ssid}\" here (password {password}), then run `leap pair` again:\n\
         \x20      leap finds the phone as this computer's gateway.\n\
         \x20 Wi-Fi, same network: leap pair -H PHONE-ADDRESS (the phone's Wi-Fi settings show it)."
    )
}

enum Event {
    Served,
    User(String),
}

/// Serves the key script to `phone` only (anyone with `None`), until `stop`.
fn serve(
    listener: TcpListener,
    phone: Option<IpAddr>,
    script: String,
    events: mpsc::Sender<Event>,
    stop: Arc<AtomicBool>,
) {
    let _ = listener.set_nonblocking(true);
    while !stop.load(Ordering::Relaxed) {
        let (stream, peer) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(_) => {
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut reader = BufReader::new(&stream);
        let mut request = String::new();
        if reader.read_line(&mut request).is_err() {
            continue;
        }
        // Drain the headers.
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
            line.clear();
        }
        let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
        let same = |a: IpAddr, b: IpAddr| a.to_canonical() == b.to_canonical();
        let (status, body) = if phone.is_some_and(|phone| !same(peer.ip(), phone)) {
            ("403 Forbidden", String::from("echo 'leap: this is only for the phone'\n"))
        } else if let Some(user) = path.strip_prefix("/done?user=") {
            if valid_user(user) {
                let _ = events.send(Event::User(user.to_string()));
            }
            ("200 OK", String::from("ok\n"))
        } else {
            let _ = events.send(Event::Served);
            ("200 OK", script.clone())
        };
        let mut stream = stream;
        let _ = write!(
            stream,
            "HTTP/1.0 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
}

fn fastboot_present() -> bool {
    quiet("fastboot", &["--version"])
}

fn fastboot_device() -> bool {
    output("fastboot", &["devices"]).is_some_and(|text| text.lines().any(|line| !line.trim().is_empty()))
}

/// The outcome of [`pair`]: the `user@address` that logs in.
pub struct Paired {
    pub host: String,
}

/// Makes sure ssh logs in to the phone with keys, registering this
/// computer's key when it doesn't, and remembers the phone.
pub fn pair(connection: &Connection, explicit: bool) -> Result<Paired> {
    if connection.local.is_some() {
        return Ok(Paired { host: connection.host() });
    }
    let saved = Saved::load();
    let host = connection.host();
    let (user, mut address) = {
        let (user, address) = split(&host);
        (user.map(str::to_string), address.to_string())
    };
    let port = connection.port.unwrap_or(22);

    // 1. Is something there at all?
    if is_ip(&address) && !open(&address, port, Duration::from_secs(3)) {
        let found = default_gateways()
            .into_iter()
            .map(|ip| ip.to_string())
            .find(|ip| *ip != address && open(ip, port, Duration::from_secs(2)));
        match found {
            Some(gateway) if !explicit || address == DEFAULT_HOST => {
                eprintln!(
                    "leap: nothing at {address}, but {gateway}, this computer's gateway, answers SSH: \
                     the phone's hotspot, presumably. Using it."
                );
                address = gateway;
            }
            _ => bail!("{}", unreachable_help(&address)),
        }
    }
    let with_user = |user: &Option<String>| match user {
        Some(user) => format!("{user}@{address}"),
        None => address.clone(),
    };
    let remember = |user: &Option<String>| {
        let mut new = saved.clone();
        if user.is_some() {
            new.user = user.clone();
        }
        if is_ip(&address) && address != DEFAULT_HOST {
            new.wifi = Some(address.clone());
        }
        if new != saved {
            match new.store() {
                Ok(path) => eprintln!("leap: remembered the phone in {}", path.display()),
                Err(error) => eprintln!("leap: couldn't remember the phone: {error:#}"),
            }
        }
    };

    // 2. Who on the phone? Guessing this computer's user name would only
    // mean failed logins as someone who isn't there.
    let mut user = user.or_else(|| saved.user.clone());
    if user.is_none() && is_ip(&address) {
        user = ask("leap: your account name on the phone (the one you made in its setup): ")
            .filter(|name| valid_user(name));
        if user.is_some() {
            remember(&user);
        }
    }

    // 3. Does leap's key already get in?
    let host = with_user(&user);
    eprintln!("leap: checking ssh {host} with leap's key…");
    match try_log_in(connection, &host) {
        Ok(()) => {
            eprintln!("leap: it works");
            let (_, key) = local_key(connection)?;
            match keep_key(connection, &host, &key) {
                Ok(()) => eprintln!("leap: leap's key is in the phone's ~/.ssh/authorized_keys for good"),
                Err(said) => eprintln!("leap: warning: couldn't write leap's key to ~/.ssh/authorized_keys ({said})"),
            }
            remember(&user);
            return Ok(Paired { host });
        }
        Err(said) => eprintln!("leap: not yet ({said})"),
    }

    // 4. Does an SSH login that already works get in? Then use it to add
    // leap's key for good.
    let (public, key) = local_key(connection)?;
    eprintln!("leap: trying your usual SSH login, to add leap's key with it…");
    match add_key_with_existing_login(connection, &host, &key) {
        Ok(()) => {
            eprintln!("leap: added leap's key to the phone's ~/.ssh/authorized_keys");
            // sshd may want a moment, or the cable may blink: a few tries.
            let mut said = String::new();
            for attempt in 0..5 {
                if attempt > 0 {
                    thread::sleep(Duration::from_secs(2));
                }
                match try_log_in(connection, &host) {
                    Ok(()) => {
                        eprintln!("leap: paired: ssh {host} works with leap's key");
                        remember(&user);
                        return Ok(Paired { host });
                    }
                    Err(error) => said = error,
                }
            }
            bail!("added the key, but ssh with it still fails: {said}");
        }
        Err(said) => eprintln!("leap: that doesn't get in either ({said})"),
    }

    // 5. No way in from here: register the key from the phone's side.
    let phone_ip: Option<IpAddr> = (address.as_str(), port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addresses| addresses.next())
        .map(|socket| socket.ip());
    let stop = Arc::new(AtomicBool::new(false));
    let (events_tx, events) = mpsc::channel();
    eprintln!(
        "\nleap: this computer's key ({}) isn't on the phone yet; it takes keys only. Two ways in:\n",
        public.display()
    );
    let mut offered_terminal = false;
    // ChromeOS's firewall drops incoming connections: its root shell opens
    // the port for the phone while leap waits. Crostini sits behind
    // ChromeOS's NAT: the phone reaches it only through a port forward
    // (whose connections come from ChromeOS, not the phone).
    let kind = crate::tether::host();
    let crostini = kind == crate::tether::Host::Crostini;
    let mut firewall: Option<Vec<String>> = None;
    if let Some(phone_ip) = phone_ip {
        if let Some(me) = local_address_towards(phone_ip) {
            let bind = if crostini { IpAddr::from([0, 0, 0, 0]) } else { me };
            let listener = TcpListener::bind(SocketAddr::new(bind, PORT))
                .or_else(|_| TcpListener::bind(SocketAddr::new(bind, 0)));
            if let Ok(listener) = listener {
                let port = listener.local_addr()?.port();
                let me = match me {
                    _ if crostini && address == DEFAULT_HOST => "10.77.71.1".to_string(),
                    _ if crostini => "CHROMEOS-ADDRESS".to_string(),
                    IpAddr::V6(v6) => format!("[{v6}]"),
                    v4 => v4.to_string(),
                };
                if kind == crate::tether::Host::ChromeOs && crate::tether::is_root() {
                    let rule: Vec<String> = [
                        "INPUT", "-p", "tcp", "-s", &phone_ip.to_string(), "--dport",
                        &port.to_string(), "-j", "ACCEPT",
                    ]
                    .iter()
                    .map(|part| part.to_string())
                    .collect();
                    let mut insert = vec!["-I".to_string()];
                    insert.extend(rule.iter().cloned());
                    let insert: Vec<&str> = insert.iter().map(String::as_str).collect();
                    if quiet("iptables", &insert) {
                        firewall = Some(rule);
                    }
                }
                let script = format!(
                    "#!/bin/sh\n\
                     # leap: add this computer's SSH key.\n\
                     set -e\n\
                     k='{key}'\n\
                     umask 077\n\
                     mkdir -p \"$HOME/.ssh\"\n\
                     touch \"$HOME/.ssh/authorized_keys\"\n\
                     grep -qxF \"$k\" \"$HOME/.ssh/authorized_keys\" || printf '%s\\n' \"$k\" >> \"$HOME/.ssh/authorized_keys\"\n\
                     chmod 700 \"$HOME/.ssh\"\n\
                     chmod 600 \"$HOME/.ssh/authorized_keys\"\n\
                     curl -s \"http://{me}:{port}/done?user=$(id -un)\" >/dev/null || true\n\
                     echo \"leap: key added for $(id -un). Back to the computer.\"\n"
                );
                let stop = stop.clone();
                let events = events_tx.clone();
                let only = (!crostini).then_some(phone_ip);
                thread::spawn(move || serve(listener, only, script, events, stop));
                if crostini {
                    eprintln!(
                        "  The phone can't reach this Linux container by itself. In ChromeOS, add a\n  \
                         port forward for TCP {port} (Settings > About ChromeOS > Developers >\n  \
                         Linux development environment > Port forwarding), then:\n"
                    );
                }
                eprintln!("  On the phone, open a terminal and type:\n\n      curl -s {me}:{port} | sh\n");
                if cfg!(windows) || cfg!(target_os = "macos") {
                    eprintln!("  (Allow leap through the firewall if this computer asks.)\n");
                }
                offered_terminal = true;
            }
        }
    }
    let fastboot = fastboot_present();
    let or = if offered_terminal { "Or: r" } else { "R" };
    if fastboot {
        eprintln!(
            "  {or}estart the phone holding a volume key until its install screen shows;\n  \
             leap flashes the key the moment fastboot sees it.\n"
        );
    } else {
        if crostini {
            eprintln!(
                "  (In Crostini: sudo apt install fastboot, and let ChromeOS connect the phone\n  \
                 to Linux when it shows up on the install screen.)"
            );
        }
        eprintln!(
            "  {or}estart the phone holding a volume key until its install screen shows, then:\n\n      \
             fastboot flash ssh-key {}\n      fastboot reboot\n\n  \
             (fastboot is in Android's platform-tools; with it installed, leap does this for you.)\n",
            public.display()
        );
    }
    eprintln!("  Waiting… (Ctrl-C to give up)");

    let started = Instant::now();
    // ssh is tried only once there's reason to: the phone reported its
    // account (the key is in), or fastboot flashed the key. Blind polling
    // would only pile up failed logins.
    let mut next_try: Option<Instant> = None;
    let mut tries = 0;
    let mut flashed: Option<Instant> = None;
    let result = loop {
        while let Ok(event) = events.try_recv() {
            match event {
                Event::Served => eprintln!("leap: the phone fetched the key script"),
                Event::User(name) => {
                    eprintln!("leap: the phone added the key for {name}");
                    if user.as_deref() != Some(&name) {
                        user = Some(name);
                        remember(&user);
                    }
                    next_try = Some(Instant::now());
                    tries = 0;
                }
            }
        }
        if fastboot && flashed.is_none() && fastboot_device() {
            eprintln!("leap: the phone is in fastboot; flashing the key");
            if !quiet("fastboot", &["flash", "ssh-key", &public.to_string_lossy()]) {
                break Err(anyhow::anyhow!(
                    "fastboot flash ssh-key failed; is the phone on Denial's install screen?"
                ));
            }
            quiet("fastboot", &["reboot"]);
            eprintln!("leap: key flashed; the phone is restarting (this takes a minute)");
            flashed = Some(Instant::now());
            next_try = Some(Instant::now() + Duration::from_secs(20));
            tries = 0;
        }
        if next_try.is_some_and(|at| Instant::now() >= at) {
            let host = with_user(&user);
            tries += 1;
            if is_ip(&address) && !open(&address, port, Duration::from_secs(2)) {
                eprintln!("leap: the phone doesn't answer on {address} yet");
            } else {
                eprintln!("leap: checking ssh {host}…");
                match try_log_in(connection, &host) {
                    Ok(()) => break Ok(host),
                    Err(said) => eprintln!("leap: not yet: {said}"),
                }
            }
            // After a flash the phone takes a minute to boot; otherwise a
            // few quick retries ride out a blinking cable.
            let limit = if flashed.is_some() { 12 } else { 5 };
            next_try = if tries < limit {
                Some(Instant::now() + Duration::from_secs(if flashed.is_some() { 10 } else { 3 }))
            } else {
                eprintln!(
                    "leap: still no luck. Check the cable (ping {address}), then run `leap pair` again."
                );
                None
            };
        }
        if started.elapsed() > Duration::from_secs(30 * 60) {
            break Err(anyhow::anyhow!("gave up waiting for the key to land"));
        }
        thread::sleep(Duration::from_millis(500));
    };
    stop.store(true, Ordering::Relaxed);
    if let Some(rule) = firewall {
        let mut delete = vec!["-D"];
        delete.extend(rule.iter().map(String::as_str));
        quiet("iptables", &delete);
    }
    let mut host = result?;
    // The script reports the account right after adding the key; ssh may
    // have got in first (same name here as there): keep the name anyway.
    thread::sleep(Duration::from_millis(300));
    while let Ok(event) = events.try_recv() {
        if let Event::User(name) = event {
            if user.is_none() {
                user = Some(name);
                host = with_user(&user);
            }
        }
    }
    eprintln!("leap: paired: ssh {host} works with this computer's key");
    remember(&user);
    Ok(Paired { host })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn remakes_a_key_missing_its_private_half() {
        let dir = std::env::temp_dir().join(format!("leap-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let private = dir.join("id_ed25519");
        let made = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&private)
            .status()
            .unwrap();
        assert!(made.success());
        let old = std::fs::read_to_string(pub_of(&private)).unwrap();
        std::fs::remove_file(&private).unwrap();
        let connection = Connection {
            host: None,
            port: None,
            ssh: "ssh".into(),
            ssh_options: vec![format!("IdentityFile={}", private.display())],
            local: None,
        };
        let (public, key) = local_key(&connection).unwrap();
        assert!(private.is_file(), "the private half is back");
        assert_eq!(public, pub_of(&private));
        assert!(!old.contains(key.split_whitespace().nth(1).unwrap()), "a new key");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn splits_hosts() {
        assert_eq!(split("kris@10.77.71.2"), (Some("kris"), "10.77.71.2"));
        assert_eq!(split("phone"), (None, "phone"));
        assert!(is_ip("10.77.71.2") && is_ip("[fe80::1]") && !is_ip("phone"));
    }

    #[test]
    fn randoms_differ_and_fit() {
        let a = random(10);
        assert_eq!(a.len(), 10);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(a, random(10));
    }

    #[test]
    fn serves_only_the_phone() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let phone: IpAddr = "127.0.0.1".parse().unwrap();
        let handle = {
            let stop = stop.clone();
            thread::spawn(move || serve(listener, Some(phone), "echo hi\n".into(), tx, stop))
        };
        let get = |path: &str| {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(stream, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let mut text = String::new();
            stream.read_to_string(&mut text).unwrap();
            text
        };
        assert!(get("/").ends_with("echo hi\n"));
        assert!(get("/done?user=kris").contains("200 OK"));
        assert!(matches!(rx.recv().unwrap(), Event::Served));
        assert!(matches!(rx.recv().unwrap(), Event::User(name) if name == "kris"));
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
    }
}
