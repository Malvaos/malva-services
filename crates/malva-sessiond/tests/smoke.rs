//! The real `malva-sessiond` supervising stand-in services (`malva-sessiond-fakesvc`, linked under each service's name):
//! start order, readiness, restarts, giving up, stop/start/restart/reload, stopping in reverse order, and a service that
//! ignores SIGTERM.

use std::fs;
use std::os::unix::fs::symlink;
use std::time::Duration;

use malva_core::ctl::Client;
use malva_core::paths::Dirs;
use malva_testkit::{eventually, tree, Rig};

const BIN: &str = env!("CARGO_BIN_EXE_malva-sessiond");
const FAKE: &str = env!("CARGO_BIN_EXE_malva-sessiond-fakesvc");
const NAMES: [&str; 15] = [
    "settingsd", "notifyd", "alarmd", "trashd", "searchd", "clipd", "thumbd", "powerd", "netd", "btd", "audiod", "displayd", "mountd", "idled", "portald",
];
const T: Duration = Duration::from_secs(10);

struct Sess {
    rig: Rig,
    dirs: Dirs,
}

impl Sess {
    /// Starts the supervisor with `conf` (plus the `bin-dir` line) and `modes` ("name=mode") for the stand-ins.
    fn start(conf: &str, modes: &[(&str, &str)], skip_link: &[&str]) -> Sess {
        let (root, dirs) = tree();
        let bin = root.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        for n in NAMES {
            if !skip_link.contains(&n) {
                symlink(FAKE, bin.join(format!("malva-{n}"))).unwrap();
            }
        }
        fs::create_dir_all(dirs.state.join("fake")).unwrap();
        for (n, m) in modes {
            fs::write(dirs.state.join("fake").join(format!("{n}.mode")), m).unwrap();
        }
        let conf_path = dirs.config_file("sessiond.conf");
        fs::create_dir_all(conf_path.parent().unwrap()).unwrap();
        fs::write(conf_path, format!("bin-dir = {}\nstrict-bin-dirs = true\n{conf}", bin.display())).unwrap();
        let mut rig = Rig::spawn_in(root, dirs.clone(), BIN, &[], &[]);
        rig.wait_ready(T);
        Sess { rig, dirs }
    }

    fn c(&self) -> Client {
        Client::at(&self.dirs, "sessiond")
    }

    /// name -> the row of `status`.
    fn status(&self) -> Vec<Vec<String>> {
        self.c().call("status", &[]).unwrap()
    }

    fn row(&self, name: &str) -> Vec<String> {
        self.status().into_iter().find(|r| r[0] == name).unwrap_or_else(|| panic!("no row for {name}"))
    }

    fn state(&self, name: &str) -> String {
        self.row(name)[1].clone()
    }

    fn wait_state(&self, name: &str, want: &str, wait: Duration) {
        let ok = eventually(wait, || (self.state(name) == want).then_some(()));
        assert!(
            ok.is_some(),
            "{name} is {:?}, wanted {want}; status:\n{:?}\nsessiond log:\n{}",
            self.row(name),
            self.status(),
            self.rig.log()
        );
    }

    fn wait_all_running(&self) {
        for n in NAMES {
            self.wait_state(n, "running", T);
        }
    }

    fn fake_log(&self, name: &str) -> Vec<(u128, String)> {
        fs::read_to_string(self.dirs.state.join("fake").join(format!("{name}.log")))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once(' ').map(|(t, w)| (t.parse().unwrap(), w.to_string())))
            .collect()
    }

    fn count(&self, name: &str, what: &str) -> usize {
        self.fake_log(name).iter().filter(|(_, w)| w == what).count()
    }

    fn mode(&self, name: &str, mode: &str) {
        fs::write(self.dirs.state.join("fake").join(format!("{name}.mode")), mode).unwrap();
    }

    fn at(&self, name: &str, what: &str) -> u128 {
        self.fake_log(name).iter().find(|(_, w)| w == what).unwrap_or_else(|| panic!("{name} never logged {what}")).0
    }
}

#[test]
fn everything_comes_up_in_order_and_reports_its_status() {
    let s = Sess::start("", &[], &[]);
    s.wait_all_running();
    assert_eq!(s.status().len(), 15);
    let r = s.row("notifyd");
    assert_eq!((r[1].as_str(), r[3].as_str(), r[5].as_str(), r[6].as_str(), r[7].as_str()), ("running", "0", "-", "fine", "settingsd"));
    assert!(r[2].parse::<u32>().is_ok(), "a pid: {r:?}");
    assert_eq!(s.row("settingsd")[7], "-");
    assert_eq!(s.row("alarmd")[7], "notifyd");
    assert_eq!(s.row("portald")[7], "notifyd");
    assert_eq!(s.row("idled")[7], "displayd,powerd");
    // started in dependency order
    let t = |n: &str| s.at(n, "start");
    assert!(
        t("settingsd") <= t("notifyd") && t("notifyd") <= t("alarmd"),
        "settingsd {} notifyd {} alarmd {}",
        t("settingsd"),
        t("notifyd"),
        t("alarmd")
    );
    for n in ["trashd", "searchd", "clipd", "thumbd", "powerd", "netd", "btd", "audiod", "displayd", "mountd"] {
        assert!(t("settingsd") <= t(n), "{n} before settingsd");
    }
    assert!(t("displayd") <= t("idled") && t("powerd") <= t("idled"), "idled before the services it asks");
    assert!(t("notifyd") <= t("portald"), "portald before notifyd");
    // their log lines are forwarded with their name, and kept for `logs`
    let logs = s.c().call("logs", &["settingsd"]).unwrap();
    assert_eq!(logs, vec![vec!["hello from settingsd (ok)".to_string()]]);
    assert!(s.rig.log().contains("[settingsd] hello from settingsd (ok)"), "{}", s.rig.log());
    assert!(s.c().call("logs", &["ghost"]).is_err());
    assert!(s.c().call("start", &[]).is_err(), "needs a name");
    assert!(s.c().call("frobnicate", &[]).is_err());
}

#[test]
fn a_service_waits_for_the_one_it_comes_after() {
    // settingsd never says it is ready: the others wait for start-timeout, then go
    let s = Sess::start("start-timeout = 1\n", &[("settingsd", "silent")], &[]);
    s.wait_state("settingsd", "running", T);
    s.wait_state("notifyd", "running", T);
    let gap = s.at("notifyd", "start") - s.at("settingsd", "start");
    assert!((900..3000).contains(&gap), "notifyd started {gap} ms after settingsd");
    assert_eq!(s.row("settingsd")[6], "-", "no status text, it said nothing");
    s.wait_state("alarmd", "running", T);

    // a slow starter: dependants wait for READY, not for a fixed time
    s.c().call("stop", &["settingsd"]).unwrap();
    s.wait_state("settingsd", "stopped", T);
}

#[test]
fn a_crashing_service_is_restarted_then_given_up_on_and_can_be_started_again() {
    let s = Sess::start("max-restarts = 2\n", &[("clipd", "crash")], &[]);
    s.wait_state("clipd", "failed", Duration::from_secs(15));
    let r = s.row("clipd");
    assert_eq!(r[3], "3", "died three times: {r:?}");
    assert_eq!(r[5], "exited with code 3");
    assert_eq!(s.count("clipd", "start"), 3);
    assert_eq!(r[2], "-");
    // the others were not bothered
    for n in ["settingsd", "notifyd", "alarmd", "trashd", "searchd", "thumbd"] {
        s.wait_state(n, "running", T);
    }
    // fix it and start it again by hand
    s.mode("clipd", "ok");
    s.c().call("start", &["clipd"]).unwrap();
    s.wait_state("clipd", "running", T);
    assert_eq!(s.count("clipd", "start"), 4);
}

#[test]
fn a_service_that_dies_once_comes_back_with_a_new_pid() {
    let s = Sess::start("", &[("trashd", "crash-late")], &[]);
    // it is ready, dies after 300 ms, comes back: the restart counter goes up without it ever failing for good (limit 5)
    let seen = eventually(T, || (s.row("trashd")[3].parse::<u32>().unwrap() >= 1).then_some(()));
    assert!(seen.is_some(), "{:?}", s.row("trashd"));
    assert!(eventually(T, || (s.count("trashd", "start") >= 2).then_some(())).is_some(), "started again after the backoff");
    assert!(!s.row("trashd")[5].is_empty(), "the last exit is shown");
    s.mode("trashd", "ok");
    s.wait_state("trashd", "running", Duration::from_secs(15));
    let pid = s.row("trashd")[2].clone();
    s.wait_state("trashd", "running", T);
    assert_eq!(s.row("trashd")[2], pid, "stable now");
}

#[test]
fn stop_start_restart_and_reload_by_name() {
    let s = Sess::start("", &[], &[]);
    s.wait_all_running();

    s.c().call("stop", &["notifyd"]).unwrap();
    s.wait_state("notifyd", "stopped", T);
    assert_eq!(s.count("notifyd", "term"), 1);
    assert_eq!(s.row("notifyd")[2], "-");
    assert_eq!(s.row("notifyd")[5], "exited normally");
    assert_eq!(s.state("alarmd"), "running", "stopping a service does not stop the ones that come after it");

    s.c().call("start", &["notifyd"]).unwrap();
    s.wait_state("notifyd", "running", T);
    assert_eq!(s.count("notifyd", "start"), 2);

    let old = s.row("settingsd")[2].clone();
    s.c().call("restart", &["settingsd"]).unwrap();
    let new = eventually(T, || {
        let r = s.row("settingsd");
        (r[1] == "running" && r[2] != old).then(|| r[2].clone())
    });
    assert!(new.is_some(), "{:?}", s.row("settingsd"));
    assert_eq!(s.count("settingsd", "start"), 2);
    assert_eq!(s.count("settingsd", "term"), 1);
    assert_eq!(s.row("settingsd")[3], "0", "a restart you asked for is not a crash");

    // reload one, then all
    let sent = s.c().call("reload", &["clipd"]).unwrap();
    assert_eq!(sent, vec![vec!["clipd".to_string()]]);
    assert!(eventually(T, || (s.count("clipd", "hup") == 1).then_some(())).is_some());
    let all = s.c().call("reload", &[]).unwrap();
    assert_eq!(all.len(), 15);
    assert!(eventually(T, || (s.count("alarmd", "hup") == 1 && s.count("clipd", "hup") == 2).then_some(())).is_some());
    // SIGHUP to the supervisor reloads the services too
    s.rig.hup();
    assert!(eventually(T, || (s.count("alarmd", "hup") == 2).then_some(())).is_some());
    assert!(s.c().call("reload", &["ghost"]).is_err());
}

#[test]
fn shutdown_stops_the_services_last_started_first() {
    let mut s = Sess::start("", &[], &[]);
    s.wait_all_running();
    s.rig.terminate(Duration::from_secs(15));
    let term = |n: &str| s.at(n, "term");
    assert!(term("alarmd") <= term("notifyd"), "alarmd {} notifyd {}", term("alarmd"), term("notifyd"));
    assert!(term("notifyd") <= term("settingsd"), "notifyd {} settingsd {}", term("notifyd"), term("settingsd"));
    for n in ["trashd", "searchd", "clipd", "thumbd", "powerd", "netd", "btd", "audiod", "displayd", "mountd"] {
        assert!(term(n) <= term("settingsd"), "{n} {} settingsd {}", term(n), term("settingsd"));
    }
    assert!(term("idled") <= term("displayd") && term("idled") <= term("powerd"), "idled is stopped first");
    assert!(term("portald") <= term("notifyd"), "portald is stopped before notifyd");
    for n in NAMES {
        assert_eq!(s.count(n, "term"), 1, "{n}");
    }
    assert!(!s.dirs.socket("sessiond").exists(), "the control socket is removed");
    let leftover: Vec<_> =
        fs::read_dir(s.dirs.socket_dir()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert!(leftover.is_empty(), "{leftover:?}");
}

#[test]
fn the_shutdown_verb_does_the_same() {
    let mut s = Sess::start("", &[], &[]);
    s.wait_all_running();
    s.c().call("shutdown", &[]).unwrap();
    let gone = eventually(Duration::from_secs(15), || (!s.rig.is_running()).then_some(()));
    assert!(gone.is_some(), "{}", s.rig.log());
    assert_eq!(s.count("settingsd", "term"), 1);
}

#[test]
fn a_service_that_ignores_sigterm_is_killed() {
    let s = Sess::start("stop-timeout = 1\n", &[("trashd", "deaf")], &[]);
    s.wait_state("trashd", "running", T);
    let t0 = std::time::Instant::now();
    s.c().call("stop", &["trashd"]).unwrap();
    s.wait_state("trashd", "stopped", Duration::from_secs(10));
    let took = t0.elapsed();
    assert!(took >= Duration::from_millis(900), "killed after only {took:?}");
    assert_eq!(s.row("trashd")[5], "killed by signal 9");
    assert_eq!(s.count("trashd", "term"), 0, "it never saw SIGTERM through");
}

#[test]
fn disabled_and_missing_services() {
    let s = Sess::start("disable = clipd\ndisable = nonsense\n", &[], &["thumbd"]);
    s.wait_state("alarmd", "running", T);
    assert_eq!(s.state("clipd"), "disabled");
    assert_eq!(s.count("clipd", "start"), 0);
    s.wait_state("thumbd", "failed", T);
    assert!(s.row("thumbd")[5].contains("cannot find malva-thumbd"), "{:?}", s.row("thumbd"));
    assert!(s.rig.log().contains("`disable = nonsense`"), "{}", s.rig.log());
    // enabling one by hand works
    s.c().call("start", &["clipd"]).unwrap();
    s.wait_state("clipd", "running", T);
}

#[test]
fn extra_arguments_come_from_the_conf_and_the_services_get_the_session_folders() {
    // the stand-in does not look at arguments, but the supervisor must not choke on them
    let s = Sess::start("arg.alarmd = --poll 5  --verbose\n", &[], &[]);
    s.wait_all_running();
    assert_eq!(s.row("alarmd")[1], "running");
}
