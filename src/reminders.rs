//! Local calendar input -> UTC instants. No network or background service.
use serde::{Deserialize, Serialize};
use windows_sys::Win32::{
    Foundation::{FILETIME, SYSTEMTIME},
    System::Time::{
        FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime,
        TzSpecificLocalTimeToSystemTime,
    },
};
const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
const TICKS_PER_MS: u64 = 10_000;
const LAST_MS_9999: u64 = 253_402_300_799_999;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Reminder {
    pub enabled: bool,
    pub due_at: u64,
    pub early_at: Option<u64>,
    #[serde(default)]
    pub early_note: String,
    #[serde(default)]
    pub due_sent: bool,
    #[serde(default)]
    pub early_sent: bool,
}
impl Reminder {
    /// Changing a label or toggling a reminder does not re-arm a delivered alert.
    pub fn inherit_delivery(&mut self, old: Option<&Self>) {
        self.due_sent = old.is_some_and(|r| r.due_at == self.due_at && r.due_sent);
        self.early_sent = old.is_some_and(|r| r.early_at == self.early_at && r.early_sent);
    }
    pub fn validate(&self) -> Result<(), String> {
        if self.due_at > LAST_MS_9999 {
            return Err("提醒时间超出范围".into());
        }
        if self.early_at.is_some_and(|t| t >= self.due_at) {
            return Err("提前提醒时间必须早于到点时间".into());
        }
        if self.early_note.contains('\0') || self.early_note.chars().count() > 1000 {
            return Err("提醒备注包含无效字符或超过 1000 字".into());
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Notification {
    pub task_id: u64,
    pub title: String,
    pub text: String,
    pub scheduled_at: u64,
    pub acknowledged: bool,
}

#[cfg(test)]
fn before(s: &str) -> Option<u16> {
    let chars: String = s.chars().rev().take_while(|c| c.is_ascii_digit()).collect();
    chars.chars().rev().collect::<String>().parse().ok()
}
#[cfg(test)]
fn after(s: &str) -> Option<u16> {
    s.chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .ok()
}
#[cfg(test)]
pub fn current_year() -> u16 {
    unsafe {
        let mut t = SYSTEMTIME::default();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t);
        t.wYear
    }
}
#[cfg(test)]
pub fn infer(text: &str, year: u16) -> Option<String> {
    let normalized = text.replace('：', ":");
    let s = normalized.as_str();
    let colon = s.find(':')?;
    let hour = before(&s[..colon])?;
    let minute = after(&s[colon + 1..])?;
    let (year, month, day) = if let (Some(m), Some(d)) = (s.find('月'), s.find('日')) {
        let y = s.find('年').and_then(|p| before(&s[..p])).unwrap_or(year);
        if d <= m {
            return None;
        }
        (y, before(&s[..m])?, before(&s[..d])?)
    } else {
        let part = s[..colon].split_whitespace().next()?;
        let nums: Vec<u16> = part
            .split('-')
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        match nums.as_slice() {
            [y, m, d] => (*y, *m, *d),
            [m, d] => (year, *m, *d),
            _ => return None,
        }
    };
    if !valid_date(year, month, day, hour, minute) {
        return None;
    }
    Some(format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}"
    ))
}
fn valid_date(y: u16, m: u16, d: u16, h: u16, min: u16) -> bool {
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) || h > 23 || min > 59 {
        return false;
    }
    let leap = y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
    let max = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ][m as usize - 1];
    d > 0 && d <= max
}
#[cfg(test)]
pub fn parse_local(input: &str) -> Result<u64, String> {
    let canonical = infer(input.trim(), current_year())
        .ok_or("请输入有效日期，例如 2026-09-09 19:00（也支持 9月9日 19:00）")?;
    let nums: Vec<u16> = canonical
        .split(['-', ' ', ':'])
        .map(|s| s.parse().unwrap())
        .collect();
    let local = SYSTEMTIME {
        wYear: nums[0],
        wMonth: nums[1],
        wDay: nums[2],
        wHour: nums[3],
        wMinute: nums[4],
        ..Default::default()
    };
    convert(local)
}

fn convert(local: SYSTEMTIME) -> Result<u64, String> {
    if !valid_date(
        local.wYear,
        local.wMonth,
        local.wDay,
        local.wHour,
        local.wMinute,
    ) {
        return Err("日期或时间无效".into());
    }
    unsafe {
        let mut utc = SYSTEMTIME::default();
        let mut ft = FILETIME::default();
        if TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut utc) == 0
            || SystemTimeToFileTime(&utc, &mut ft) == 0
        {
            return Err("无法转换此日期时间".into());
        }
        let ticks = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
        let ms = ticks.checked_sub(UNIX_EPOCH_TICKS).ok_or("日期超出范围")? / TICKS_PER_MS;
        // Windows normalizes times skipped by a DST transition. The minute
        // presented by the picker must survive a round trip through UTC.
        if !local_time(ms).is_some_and(|t| {
            (t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute)
                == (
                    local.wYear,
                    local.wMonth,
                    local.wDay,
                    local.wHour,
                    local.wMinute,
                )
        }) {
            return Err("该本地时间不存在（可能遇到夏令时切换），请换一个时间".into());
        }
        Ok(ms)
    }
}
pub fn format_local(ms: u64) -> String {
    let Some(local) = local_time(ms) else {
        return String::new();
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
    )
}
pub fn local_time(ms: u64) -> Option<SYSTEMTIME> {
    unsafe {
        let ticks = ms
            .checked_mul(TICKS_PER_MS)?
            .checked_add(UNIX_EPOCH_TICKS)?;
        let ft = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        let mut utc = SYSTEMTIME::default();
        let mut local = SYSTEMTIME::default();
        if FileTimeToSystemTime(&ft, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0
        {
            None
        } else {
            Some(local)
        }
    }
}
pub fn configured_time(
    enabled: bool,
    due_local: SYSTEMTIME,
    early_local: Option<SYSTEMTIME>,
    note: &str,
    old: Option<&Reminder>,
) -> Result<Reminder, String> {
    if !enabled && let Some(previous) = old {
        return Ok(Reminder {
            enabled: false,
            ..previous.clone()
        });
    }
    let due_at = convert(due_local)?;
    let early_at = if enabled {
        early_local.map(convert).transpose()?
    } else {
        None
    };
    configured_ms(enabled, due_at, early_at, note, old)
}

/// Unix milliseconds from an API request are already UTC instants. Avoid a
/// local-time round trip, which can change the instant near a DST transition.
pub fn configured_ms(
    enabled: bool,
    due_at: u64,
    early_at: Option<u64>,
    note: &str,
    old: Option<&Reminder>,
) -> Result<Reminder, String> {
    let mut reminder = Reminder {
        enabled,
        due_at,
        early_at,
        early_note: note.to_owned(),
        due_sent: false,
        early_sent: false,
    };
    reminder.validate()?;
    reminder.inherit_delivery(old);
    Ok(reminder)
}
#[cfg(test)]
pub fn configured(
    enabled: bool,
    due: &str,
    early: &str,
    note: &str,
    old: Option<&Reminder>,
) -> Result<Option<Reminder>, String> {
    if due.trim().is_empty() {
        if enabled {
            return Err("开启提醒前，请先填写到点时间".into());
        }
        return Ok(None);
    }
    let due_at = parse_local(due)?;
    let early_at = if early.trim().is_empty() {
        None
    } else {
        Some(parse_local(early)?)
    };
    configured_time(
        enabled,
        local_time(due_at).unwrap(),
        early_at.and_then(local_time),
        note,
        old,
    )
    .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn api_milliseconds_preserve_precision_and_only_matching_delivery_flags() {
        let due = 1_800_000_000_123;
        let early = due - 60_000;
        let mut sent = configured_ms(true, due, Some(early), "备注", None).unwrap();
        assert_eq!(sent.due_at, due);
        assert_eq!(sent.early_at, Some(early));
        sent.due_sent = true;
        sent.early_sent = true;
        let disabled = configured_ms(false, due, Some(early), "改", Some(&sent)).unwrap();
        assert!(!disabled.enabled && disabled.due_sent && disabled.early_sent);
        let changed = configured_ms(true, due + 1, Some(early), "", Some(&sent)).unwrap();
        assert!(!changed.due_sent && changed.early_sent);
        let changed = configured_ms(true, due, Some(early - 1), "", Some(&sent)).unwrap();
        assert!(changed.due_sent && !changed.early_sent);
        assert!(configured_ms(true, due, Some(due), "", None).is_err());
        assert!(configured_ms(true, u64::MAX, None, "", None).is_err());
        assert!(configured_ms(true, due, None, "\0", None).is_err());
    }

    #[test]
    fn parses_user_example() {
        assert_eq!(
            infer("9月9日 19:00 vivo 宣讲会", 2026).unwrap(),
            "2026-09-09 19:00"
        );
    }
    #[test]
    fn rejects_invalid_dates() {
        assert!(infer("2月30日 19:00", 2026).is_none());
        assert!(infer("9月9日 25:00", 2026).is_none());
        assert!(infer("没有日期 19:00", 2026).is_none());
    }
    #[test]
    fn local_round_trip() {
        let t = parse_local("2026-09-09 19:00").unwrap();
        assert_eq!(format_local(t), "2026-09-09 19:00");
    }
    #[test]
    fn earlier_must_be_earlier() {
        assert!(configured(true, "2026-09-09 19:00", "2026-09-09 20:00", "", None).is_err());
    }
    #[test]
    fn preserves_delivery_on_unrelated_edit() {
        let mut old = configured(true, "2026-09-09 19:00", "", "", None)
            .unwrap()
            .unwrap();
        old.due_sent = true;
        assert!(
            configured(true, &format_local(old.due_at), "", "", Some(&old))
                .unwrap()
                .unwrap()
                .due_sent
        );
    }

    #[test]
    fn date_picker_validates_leap_days_and_minutes() {
        let mut due = SYSTEMTIME {
            wYear: 2028,
            wMonth: 2,
            wDay: 29,
            wHour: 12,
            ..Default::default()
        };
        let valid = configured_time(true, due, None, "", None).unwrap();
        assert_eq!(format_local(valid.due_at), "2028-02-29 12:00");
        due.wYear = 2100;
        assert!(configured_time(true, due, None, "", None).is_err());
        due.wDay = 28;
        due.wMinute = 60;
        assert!(configured_time(true, due, None, "", None).is_err());
    }

    #[test]
    fn disabling_preserves_existing_schedule_without_revalidating_the_picker() {
        let old = configured(true, "2026-09-09 19:00", "2026-09-09 18:00", "note", None)
            .unwrap()
            .unwrap();
        let disabled = configured_time(false, SYSTEMTIME::default(), None, "", Some(&old)).unwrap();
        assert_eq!(
            disabled,
            Reminder {
                enabled: false,
                ..old
            }
        );
    }

    #[test]
    fn validation_matches_picker_limits() {
        let mut r = configured(true, "2026-09-09 19:00", "", "", None)
            .unwrap()
            .unwrap();
        r.due_at = u64::MAX;
        assert!(r.validate().is_err());
        r.due_at = LAST_MS_9999;
        assert!(r.validate().is_ok());
        r.early_at = Some(r.due_at);
        assert!(r.validate().is_err());
        r.early_at = None;
        r.early_note = "\0".into();
        assert!(r.validate().is_err());
        r.early_note = "测".repeat(1001);
        assert!(r.validate().is_err());
        assert!(local_time(u64::MAX).is_none());
    }
}
