//! What the daemon schedules: the Clock's alarms and timers and the Calendar's events, read from the apps' own files with
//! the apps' own parsers (see `vendored/README.md`). Files are only read again when their size or time changed.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use malva_core::fsutil;

use crate::alarms::Alarms;
use crate::ics;
use crate::model::Event;
use crate::timers::Timers;

type Stamp = Option<(i128, u64)>;

#[derive(Default)]
pub struct Sources {
    pub clock_dir: PathBuf,
    pub calendar_dir: PathBuf,
    pub alarms: Alarms,
    pub timers: Timers,
    /// Events of the calendars that are switched on.
    pub events: Vec<Event>,
    alarms_stamp: Stamp,
    timers_stamp: Stamp,
    cal_stamps: HashMap<String, Stamp>,
    cal_offset: Option<i32>,
}

/// What changed in a [`Sources::refresh`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changed {
    pub alarms: bool,
    pub timers: bool,
    pub events: bool,
}

/// The calendars that are switched off, from `calendars.conf` (`id<TAB>name<TAB>colour<TAB>visible`).
pub fn hidden_calendars(conf: &str) -> Vec<String> {
    conf.lines()
        .filter_map(|l| {
            let mut it = l.split('\t');
            let id = it.next()?.trim();
            let _name = it.next()?;
            let _colour = it.next();
            let visible = it.next().map(|v| v.trim() != "0").unwrap_or(true);
            (!id.is_empty() && !visible).then(|| id.to_string())
        })
        .collect()
}

impl Sources {
    pub fn new(clock_dir: PathBuf, calendar_dir: PathBuf) -> Sources {
        Sources { clock_dir, calendar_dir, ..Sources::default() }
    }

    /// Re-reads whatever file changed. `offset` is the local UTC offset the calendar's UTC times are converted with; when it
    /// changes (daylight saving) the events are read again.
    pub fn refresh(&mut self, offset: i32) -> Changed {
        let mut ch = Changed::default();

        let p = self.clock_dir.join("alarms.conf");
        let st = fsutil::stamp(&p);
        if st != self.alarms_stamp {
            self.alarms_stamp = st;
            self.alarms = fs::read_to_string(&p).map(|t| Alarms::parse(&t)).unwrap_or_default();
            ch.alarms = true;
        }
        let p = self.clock_dir.join("timers.conf");
        let st = fsutil::stamp(&p);
        if st != self.timers_stamp {
            self.timers_stamp = st;
            self.timers = fs::read_to_string(&p).map(|t| Timers::parse(&t)).unwrap_or_default();
            ch.timers = true;
        }

        let stamps = self.calendar_stamps();
        if stamps != self.cal_stamps || self.cal_offset != Some(offset) {
            self.cal_stamps = stamps;
            self.cal_offset = Some(offset);
            self.events = self.load_events(offset);
            ch.events = true;
        }
        ch
    }

    fn calendar_stamps(&self) -> HashMap<String, Stamp> {
        let mut m = HashMap::new();
        m.insert("calendars.conf".to_string(), fsutil::stamp(&self.calendar_dir.join("calendars.conf")));
        if let Ok(rd) = fs::read_dir(&self.calendar_dir) {
            for e in rd.flatten() {
                if let Some(name) = e.file_name().to_str().filter(|n| n.ends_with(".ics")) {
                    m.insert(name.to_string(), fsutil::stamp(&e.path()));
                }
            }
        }
        m
    }

    fn load_events(&self, offset: i32) -> Vec<Event> {
        let hidden = fs::read_to_string(self.calendar_dir.join("calendars.conf")).map(|t| hidden_calendars(&t)).unwrap_or_default();
        let mut ids: Vec<String> = self.cal_stamps.keys().filter_map(|n| n.strip_suffix(".ics").map(str::to_string)).collect();
        ids.sort();
        let mut out = Vec::new();
        for id in ids {
            if hidden.contains(&id) {
                continue;
            }
            if let Ok(text) = fs::read_to_string(self.calendar_dir.join(format!("{id}.ics"))) {
                out.extend(ics::parse(&text, &id, offset));
            }
        }
        out
    }

    pub fn clock_alarms_path(&self) -> PathBuf {
        self.clock_dir.join("alarms.conf")
    }

    pub fn clock_timers_path(&self) -> PathBuf {
        self.clock_dir.join("timers.conf")
    }

    /// Saves the alarms the way the Clock does (whole file, then rename) and remembers the new stamp so it is not "re-read".
    pub fn save_alarms(&mut self) -> std::io::Result<()> {
        let p = self.clock_alarms_path();
        write_whole(&p, &self.alarms.format())?;
        self.alarms_stamp = fsutil::stamp(&p);
        Ok(())
    }

    pub fn save_timers(&mut self) -> std::io::Result<()> {
        let p = self.clock_timers_path();
        write_whole(&p, &self.timers.format())?;
        self.timers_stamp = fsutil::stamp(&p);
        Ok(())
    }
}

fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    fsutil::write_atomic(path, text.as_bytes(), 0o644)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_calendars_are_read_from_the_conf() {
        let conf = "home\tHome\t0\t1\nwork\tWork\t2\t0\nold\tOld\t1\n\nbad\n";
        assert_eq!(hidden_calendars(conf), ["work"]);
    }

    #[test]
    fn files_are_read_once_and_again_when_they_change() {
        let d = tempfile::tempdir().unwrap();
        let (clock, cal) = (d.path().join("clock"), d.path().join("cal"));
        fs::create_dir_all(&clock).unwrap();
        fs::create_dir_all(&cal).unwrap();
        fs::write(clock.join("alarms.conf"), "[alarm]\nid=1\ntime=07:30\nlabel=Wake\ndays=31\nenabled=true\nsnooze=true\n").unwrap();
        fs::write(
            cal.join("home.ics"),
            "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:a@x\nSUMMARY:Dentist\nDTSTART:20261215T100000\nDTEND:20261215T110000\nBEGIN:VALARM\nTRIGGER:-PT15M\nEND:VALARM\nEND:VEVENT\nEND:VCALENDAR\n",
        )
        .unwrap();
        fs::write(cal.join("work.ics"), "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:b@x\nSUMMARY:Hidden\nDTSTART:20261215T100000\nDTEND:20261215T110000\nEND:VEVENT\nEND:VCALENDAR\n").unwrap();
        fs::write(cal.join("calendars.conf"), "home\tHome\t0\t1\nwork\tWork\t1\t0\n").unwrap();

        let mut s = Sources::new(clock, cal.clone());
        let ch = s.refresh(0);
        assert!(ch.alarms && ch.events, "the first refresh reads what exists");
        assert!(!ch.timers && s.timers.list.is_empty(), "a file that does not exist is simply empty");
        assert_eq!(s.alarms.list.len(), 1);
        assert_eq!(s.events.len(), 1, "the hidden calendar is left out");
        assert_eq!(s.events[0].title, "Dentist");
        assert_eq!(s.events[0].alarm_min, Some(15));

        assert_eq!(s.refresh(0), Changed::default(), "nothing changed, nothing read");
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(cal.join("calendars.conf"), "home\tHome\t0\t1\nwork\tWork\t1\t1\n").unwrap();
        assert!(s.refresh(0).events);
        assert_eq!(s.events.len(), 2);
        // a different UTC offset reads the events again (their UTC times move)
        assert!(s.refresh(3600).events);
        assert_eq!(s.refresh(3600), Changed::default());
    }

    #[test]
    fn missing_folders_are_empty_not_errors() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Sources::new(d.path().join("nope"), d.path().join("nope2"));
        s.refresh(0);
        assert!(s.alarms.list.is_empty() && s.timers.list.is_empty() && s.events.is_empty());
    }

    #[test]
    fn saving_does_not_look_like_an_outside_change() {
        let d = tempfile::tempdir().unwrap();
        let clock = d.path().join("clock");
        let mut s = Sources::new(clock.clone(), d.path().join("cal"));
        s.refresh(0);
        let mut a = crate::alarms::Alarm::new(0, 6, 0);
        a.days = 0;
        s.alarms.add(a);
        s.save_alarms().unwrap();
        assert!(!s.refresh(0).alarms);
        assert!(fs::read_to_string(clock.join("alarms.conf")).unwrap().contains("time=06:00"));
    }
}
