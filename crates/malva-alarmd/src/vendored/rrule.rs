//! Expands an event and its repeat rule into the occurrences that fall in a time range.

use crate::civil::{date_of_secs, days_in_month, Date, SECS_PER_DAY};
use crate::model::{Event, Freq, Occurrence, Rule};

/// Safety valve: a rule is never walked further than this many periods in one call.
const MAX_PERIODS: i64 = 200_000;

/// The nth weekday of a month: `ord` 1 = first, 2 = second ... , -1 = last, -2 = second to last.
pub fn nth_weekday(y: i32, m: u32, weekday: u32, ord: i32) -> Option<Date> {
    if ord == 0 || !(1..=12).contains(&m) {
        return None;
    }
    let dim = days_in_month(y, m);
    if ord > 0 {
        let first = Date::new(y, m, 1);
        let delta = (weekday + 7 - first.weekday()) % 7;
        let day = 1 + delta + (ord as u32 - 1) * 7;
        (day <= dim).then(|| Date::new(y, m, day))
    } else {
        let last = Date::new(y, m, dim);
        let back = (last.weekday() + 7 - weekday) % 7;
        let day = i64::from(dim) - i64::from(back) - i64::from(-ord - 1) * 7;
        (day >= 1).then(|| Date::new(y, m, day as u32))
    }
}

fn month_days(y: i32, m: u32, rule: &Rule, start: Date) -> Vec<Date> {
    let dim = days_in_month(y, m);
    let mut out: Vec<Date> = Vec::new();
    if !rule.by_day.is_empty() {
        for &(ord, wd) in &rule.by_day {
            if ord == 0 {
                for d in 1..=dim {
                    let date = Date::new(y, m, d);
                    if date.weekday() == u32::from(wd) {
                        out.push(date);
                    }
                }
            } else if let Some(d) = nth_weekday(y, m, u32::from(wd), i32::from(ord)) {
                out.push(d);
            }
        }
    } else if !rule.by_month_day.is_empty() {
        for &md in &rule.by_month_day {
            let day = if md > 0 {
                i32::from(md)
            } else {
                dim as i32 + 1 + i32::from(md)
            };
            if day >= 1 && day <= dim as i32 {
                out.push(Date::new(y, m, day as u32));
            }
        }
    } else if start.d <= dim {
        out.push(Date::new(y, m, start.d));
    }
    out.sort();
    out.dedup();
    out
}

/// The dates the rule produces in its `p`-th period (period 0 holds the start).
fn period_dates(rule: &Rule, s: Date, p: i64) -> Vec<Date> {
    let iv = i64::from(rule.interval.max(1));
    match rule.freq {
        Freq::Daily => {
            let d = s.add_days(p * iv);
            if rule.by_day.is_empty()
                || rule
                    .by_day
                    .iter()
                    .any(|&(_, wd)| u32::from(wd) == d.weekday())
            {
                vec![d]
            } else {
                Vec::new()
            }
        }
        Freq::Weekly => {
            let week = s.week_start(0).add_days(p * iv * 7);
            let mut wds: Vec<u32> = if rule.by_day.is_empty() {
                vec![s.weekday()]
            } else {
                rule.by_day.iter().map(|&(_, wd)| u32::from(wd)).collect()
            };
            wds.sort_unstable();
            wds.dedup();
            wds.into_iter()
                .map(|wd| week.add_days(i64::from(wd)))
                .filter(|d| p > 0 || *d >= s)
                .collect()
        }
        Freq::Monthly => {
            let first = s.first_of_month().add_months((p * iv) as i32);
            month_days(first.y, first.m, rule, s)
                .into_iter()
                .filter(|d| p > 0 || *d >= s)
                .collect()
        }
        Freq::Yearly => {
            let y = s.y + (p * iv) as i32;
            let dates = if rule.by_day.is_empty() {
                if Date::is_valid(y, s.m, s.d) {
                    vec![Date::new(y, s.m, s.d)]
                } else {
                    Vec::new()
                }
            } else {
                month_days(y, s.m, rule, s)
            };
            dates.into_iter().filter(|d| p > 0 || *d >= s).collect()
        }
    }
}

/// The first day that period `p` can produce a date on.
fn period_first(rule: &Rule, s: Date, p: i64) -> i64 {
    let iv = i64::from(rule.interval.max(1));
    match rule.freq {
        Freq::Daily => s.days() + p * iv,
        Freq::Weekly => s.week_start(0).days() + p * iv * 7,
        Freq::Monthly => s.first_of_month().add_months((p * iv) as i32).days(),
        Freq::Yearly => Date::new(s.y + (p * iv) as i32, 1, 1).days(),
    }
}

/// A period index safely at or before the one holding `day`.
fn period_guess(rule: &Rule, s: Date, day: i64) -> i64 {
    let iv = i64::from(rule.interval.max(1));
    let diff = day - s.days();
    let units = match rule.freq {
        Freq::Daily => diff,
        Freq::Weekly => diff.div_euclid(7),
        Freq::Monthly => diff.div_euclid(28),
        Freq::Yearly => diff.div_euclid(365),
    };
    (units.div_euclid(iv) - 2).max(0)
}

/// The occurrences of `event` that overlap `[from, to)` (floating local seconds), in time order.
pub fn expand(event: &Event, from: i64, to: i64) -> Vec<Occurrence> {
    let dur = event.duration();
    let overlaps = |s: i64| -> bool {
        if dur > 0 {
            s < to && s + dur > from
        } else {
            s >= from && s < to
        }
    };
    let Some(rule) = &event.rule else {
        return if overlaps(event.start) {
            vec![Occurrence {
                start: event.start,
                end: event.end,
            }]
        } else {
            Vec::new()
        };
    };
    let s = date_of_secs(event.start);
    let tod = event.start - s.days() * SECS_PER_DAY;
    let mut out = Vec::new();
    let to_day = (to - 1).div_euclid(SECS_PER_DAY);
    // With a COUNT every occurrence from the start has to be counted; otherwise jump close to the range.
    let mut p = if rule.count.is_some() {
        0
    } else {
        period_guess(rule, s, (from - dur).div_euclid(SECS_PER_DAY))
    };
    let mut produced: u64 = if rule.count.is_some() { 0 } else { u64::MAX };
    let limit = p + MAX_PERIODS;
    while p < limit {
        if period_first(rule, s, p) > to_day {
            break;
        }
        for d in period_dates(rule, s, p) {
            let start = d.days() * SECS_PER_DAY + tod;
            if let Some(until) = rule.until {
                if start > until {
                    return out;
                }
            }
            if let Some(count) = rule.count {
                if produced >= u64::from(count) {
                    return out;
                }
                produced += 1;
            }
            if event.exdates.contains(&start) {
                continue;
            }
            if overlaps(start) {
                out.push(Occurrence {
                    start,
                    end: start + dur,
                });
            }
        }
        p += 1;
    }
    out
}

/// True when the rule can never produce a second occurrence after `after`.
pub fn is_finished(event: &Event, after: i64) -> bool {
    match &event.rule {
        None => event.end <= after,
        Some(rule) => {
            rule.until.is_some_and(|u| u < after) && expand(event, after, i64::MAX / 4).is_empty()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::civil::to_secs;

    fn at(y: i32, m: u32, d: u32, h: u32, mi: u32) -> i64 {
        to_secs(Date::new(y, m, d), h, mi, 0)
    }
    fn day(y: i32, m: u32, d: u32) -> i64 {
        at(y, m, d, 0, 0)
    }
    fn ev(start: i64, rule: Rule) -> Event {
        let mut e = Event::new("u", "c", "t", start, start + 3600);
        e.rule = Some(rule);
        e
    }
    fn dates(occ: &[Occurrence]) -> Vec<Date> {
        occ.iter().map(|o| date_of_secs(o.start)).collect()
    }

    #[test]
    fn single_event_overlap_rules() {
        let e = Event::new("u", "c", "t", at(2026, 12, 1, 9, 0), at(2026, 12, 1, 10, 0));
        assert_eq!(expand(&e, day(2026, 12, 1), day(2026, 12, 2)).len(), 1);
        assert_eq!(expand(&e, day(2026, 12, 2), day(2026, 12, 3)).len(), 0);
        // touching ranges do not overlap
        assert_eq!(
            expand(&e, at(2026, 12, 1, 10, 0), day(2026, 12, 2)).len(),
            0
        );
        assert_eq!(
            expand(&e, day(2026, 11, 30), at(2026, 12, 1, 9, 0)).len(),
            0
        );
        assert_eq!(
            expand(&e, at(2026, 12, 1, 9, 59), at(2026, 12, 1, 10, 1)).len(),
            1
        );
    }

    #[test]
    fn multi_day_event_shows_on_every_day() {
        let e = Event::all_day("u", "c", "trip", day(2026, 12, 24), 4);
        assert_eq!(expand(&e, day(2026, 12, 26), day(2026, 12, 27)).len(), 1);
        assert_eq!(expand(&e, day(2026, 12, 28), day(2026, 12, 29)).len(), 0);
    }

    #[test]
    fn daily_with_interval_and_count() {
        let mut r = Rule::simple(Freq::Daily);
        r.interval = 3;
        r.count = Some(4);
        let e = ev(at(2026, 12, 1, 9, 0), r);
        let occ = expand(&e, day(2026, 1, 1), day(2030, 1, 1));
        assert_eq!(
            dates(&occ),
            vec![
                Date::new(2026, 12, 1),
                Date::new(2026, 12, 4),
                Date::new(2026, 12, 7),
                Date::new(2026, 12, 10)
            ]
        );
        assert_eq!(occ[0].end - occ[0].start, 3600);
    }

    #[test]
    fn daily_far_in_the_future_without_count() {
        let e = ev(at(2020, 1, 1, 9, 0), Rule::simple(Freq::Daily));
        let occ = expand(&e, day(2026, 12, 1), day(2026, 12, 4));
        assert_eq!(
            dates(&occ),
            vec![
                Date::new(2026, 12, 1),
                Date::new(2026, 12, 2),
                Date::new(2026, 12, 3)
            ]
        );
    }

    #[test]
    fn weekly_on_chosen_weekdays() {
        let mut r = Rule::simple(Freq::Weekly);
        r.by_day = vec![(0, 0), (0, 2), (0, 4)]; // Mon Wed Fri
        let e = ev(at(2026, 12, 2, 18, 0), r); // starts on a Wednesday
        let occ = expand(&e, day(2026, 12, 1), day(2026, 12, 15));
        assert_eq!(
            dates(&occ),
            vec![
                Date::new(2026, 12, 2),
                Date::new(2026, 12, 4),
                Date::new(2026, 12, 7),
                Date::new(2026, 12, 9),
                Date::new(2026, 12, 11),
                Date::new(2026, 12, 14),
            ]
        );
    }

    #[test]
    fn weekly_does_not_produce_days_before_the_start() {
        let mut r = Rule::simple(Freq::Weekly);
        r.by_day = vec![(0, 0), (0, 4)];
        let e = ev(at(2026, 12, 3, 9, 0), r); // Thursday: the Monday of that week is earlier
        let occ = expand(&e, day(2026, 11, 1), day(2026, 12, 7));
        assert_eq!(dates(&occ), vec![Date::new(2026, 12, 4)]);
    }

    #[test]
    fn biweekly() {
        let mut r = Rule::simple(Freq::Weekly);
        r.interval = 2;
        let e = ev(at(2026, 12, 1, 9, 0), r);
        let occ = expand(&e, day(2026, 12, 1), day(2027, 1, 20));
        assert_eq!(
            dates(&occ),
            vec![
                Date::new(2026, 12, 1),
                Date::new(2026, 12, 15),
                Date::new(2026, 12, 29),
                Date::new(2027, 1, 12)
            ]
        );
    }

    #[test]
    fn monthly_on_the_31st_skips_short_months() {
        let e = ev(at(2026, 1, 31, 9, 0), Rule::simple(Freq::Monthly));
        let occ = expand(&e, day(2026, 1, 1), day(2026, 6, 1));
        assert_eq!(
            dates(&occ),
            vec![
                Date::new(2026, 1, 31),
                Date::new(2026, 3, 31),
                Date::new(2026, 5, 31)
            ]
        );
    }

    #[test]
    fn monthly_nth_weekday_and_last_weekday() {
        let mut r = Rule::simple(Freq::Monthly);
        r.by_day = vec![(2, 1)]; // second Tuesday
        let e = ev(at(2026, 12, 8, 9, 0), r);
        let occ = expand(&e, day(2026, 12, 1), day(2027, 3, 1));
        assert_eq!(
            dates(&occ),
            vec![
                Date::new(2026, 12, 8),
                Date::new(2027, 1, 12),
                Date::new(2027, 2, 9)
            ]
        );

        let mut r = Rule::simple(Freq::Monthly);
        r.by_day = vec![(-1, 4)]; // last Friday
        let e = ev(at(2026, 11, 27, 9, 0), r);
        let occ = expand(&e, day(2026, 11, 1), day(2027, 2, 1));
        assert_eq!(
            dates(&occ),
            vec![
                Date::new(2026, 11, 27),
                Date::new(2026, 12, 25),
                Date::new(2027, 1, 29)
            ]
        );
    }

    #[test]
    fn monthly_last_day_with_negative_monthday() {
        let mut r = Rule::simple(Freq::Monthly);
        r.by_month_day = vec![-1];
        let e = ev(at(2026, 1, 31, 9, 0), r);
        let occ = expand(&e, day(2026, 1, 1), day(2026, 4, 1));
        assert_eq!(
            dates(&occ),
            vec![
                Date::new(2026, 1, 31),
                Date::new(2026, 2, 28),
                Date::new(2026, 3, 31)
            ]
        );
    }

    #[test]
    fn yearly_leap_day_only_in_leap_years() {
        let e = ev(at(2024, 2, 29, 9, 0), Rule::simple(Freq::Yearly));
        let occ = expand(&e, day(2024, 1, 1), day(2033, 1, 1));
        assert_eq!(
            dates(&occ),
            vec![
                Date::new(2024, 2, 29),
                Date::new(2028, 2, 29),
                Date::new(2032, 2, 29)
            ]
        );
    }

    #[test]
    fn yearly_birthday() {
        let mut e = Event::all_day("u", "c", "birthday", day(1990, 12, 14), 1);
        e.rule = Some(Rule::simple(Freq::Yearly));
        let occ = expand(&e, day(2026, 12, 1), day(2026, 12, 31));
        assert_eq!(dates(&occ), vec![Date::new(2026, 12, 14)]);
        assert_eq!(expand(&e, day(2026, 12, 15), day(2027, 12, 13)).len(), 0);
    }

    #[test]
    fn until_is_inclusive_and_count_wins_when_earlier() {
        let mut r = Rule::simple(Freq::Daily);
        r.until = Some(at(2026, 12, 3, 9, 0));
        let e = ev(at(2026, 12, 1, 9, 0), r);
        assert_eq!(expand(&e, day(2026, 12, 1), day(2027, 1, 1)).len(), 3);
        let mut r = Rule::simple(Freq::Daily);
        r.until = Some(at(2026, 12, 10, 9, 0));
        r.count = Some(2);
        let e = ev(at(2026, 12, 1, 9, 0), r);
        assert_eq!(expand(&e, day(2026, 12, 1), day(2027, 1, 1)).len(), 2);
    }

    #[test]
    fn exdates_remove_single_occurrences_but_still_count() {
        let mut r = Rule::simple(Freq::Daily);
        r.count = Some(3);
        let mut e = ev(at(2026, 12, 1, 9, 0), r);
        e.exdates = vec![at(2026, 12, 2, 9, 0)];
        let occ = expand(&e, day(2026, 12, 1), day(2027, 1, 1));
        assert_eq!(
            dates(&occ),
            vec![Date::new(2026, 12, 1), Date::new(2026, 12, 3)]
        );
    }

    #[test]
    fn range_in_the_middle_of_a_counted_series() {
        let mut r = Rule::simple(Freq::Weekly);
        r.count = Some(10);
        let e = ev(at(2026, 1, 5, 9, 0), r); // Mondays: the 10th is 9 Mar
        assert_eq!(
            dates(&expand(&e, day(2026, 3, 1), day(2026, 4, 1))),
            vec![Date::new(2026, 3, 2), Date::new(2026, 3, 9)]
        );
        assert_eq!(expand(&e, day(2026, 3, 10), day(2027, 1, 1)).len(), 0);
    }

    #[test]
    fn occurrence_that_started_before_the_range_but_overlaps_it() {
        let mut e = Event::new(
            "u",
            "c",
            "night shift",
            at(2026, 12, 1, 22, 0),
            at(2026, 12, 2, 6, 0),
        );
        e.rule = Some(Rule::simple(Freq::Daily));
        let occ = expand(&e, day(2026, 12, 5), day(2026, 12, 6));
        assert_eq!(
            dates(&occ),
            vec![Date::new(2026, 12, 4), Date::new(2026, 12, 5)]
        );
    }

    #[test]
    fn nth_weekday_edges() {
        assert_eq!(nth_weekday(2026, 12, 1, 1), Some(Date::new(2026, 12, 1))); // first Tuesday
        assert_eq!(nth_weekday(2026, 12, 1, 5), Some(Date::new(2026, 12, 29)));
        assert_eq!(nth_weekday(2026, 12, 0, 5), None); // there is no fifth Monday in Dec 2026
        assert_eq!(nth_weekday(2026, 12, 6, -1), Some(Date::new(2026, 12, 27)));
        assert_eq!(nth_weekday(2026, 2, 6, -5), None);
        assert_eq!(nth_weekday(2026, 12, 1, 0), None);
    }

    #[test]
    fn finished_series() {
        let mut r = Rule::simple(Freq::Daily);
        r.until = Some(day(2026, 12, 3));
        let e = ev(at(2026, 12, 1, 9, 0), r);
        assert!(is_finished(&e, day(2026, 12, 10)));
        assert!(!is_finished(&e, day(2026, 12, 2)));
        assert!(!is_finished(
            &ev(at(2026, 12, 1, 9, 0), Rule::simple(Freq::Daily)),
            day(2030, 1, 1)
        ));
    }
}
