//! Pure month/year calendar state and date math.
//!
//! All dates use `chrono::NaiveDate`, which has no time zone attached; the
//! "today" value is derived from `chrono::Local::now().date_naive()` so the
//! local calendar day is used rather than UTC.

use chrono::{Datelike, Days, Local, NaiveDate};

pub(crate) const WEEKDAYS: [&str; 7] = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];
pub(crate) const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const WEEKDAY_NAMES: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

const MIN_YEAR: i32 = 1;
const MAX_YEAR: i32 = 9999;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CalendarMode {
    Month,
    Year,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CalendarState {
    /// Local date captured for highlighting; refreshed when the panel syncs
    /// and whenever the Today button is used.
    pub today: NaiveDate,
    pub selected: NaiveDate,
    pub year: i32,
    pub month: u32,
    pub mode: CalendarMode,
    pub year_page: i32,
}

/// The current calendar date in the local time zone.
pub(crate) fn local_today() -> NaiveDate {
    Local::now().date_naive()
}

/// Shift `(year, month)` by `delta` months, clamping within representable
/// years instead of wrapping or panicking.
pub(crate) fn shift_month(year: i32, month: u32, delta: i32) -> (i32, u32) {
    let year = year.clamp(MIN_YEAR, MAX_YEAR);
    let month = month.clamp(1, 12);
    let index = i64::from(year - 1) * 12 + i64::from(month - 1) + i64::from(delta);
    let min = 0i64;
    let max = i64::from(MAX_YEAR - 1) * 12 + 11;
    let index = index.clamp(min, max);
    ((index / 12) as i32 + 1, (index % 12) as u32 + 1)
}

fn year_page_for(year: i32) -> i32 {
    let year = year.clamp(MIN_YEAR, MAX_YEAR);
    1 + ((year - 1) / 12) * 12
}

pub(crate) fn month_name(month: u32) -> &'static str {
    MONTH_NAMES[(month.clamp(1, 12) - 1) as usize]
}

pub(crate) fn format_full_date(date: NaiveDate) -> String {
    let weekday = WEEKDAY_NAMES[date.weekday().num_days_from_monday() as usize];
    format!(
        "{}, {} {} {}",
        weekday,
        date.day(),
        month_name(date.month()),
        date.year()
    )
}

impl CalendarState {
    pub fn new(today: NaiveDate) -> Self {
        Self {
            today,
            selected: today,
            year: today.year(),
            month: today.month(),
            mode: CalendarMode::Month,
            year_page: year_page_for(today.year()),
        }
    }

    pub fn from_local_now() -> Self {
        Self::new(local_today())
    }

    /// Refresh the highlighted "today" without disturbing navigation or
    /// selection (used when a panel state update arrives).
    pub fn refresh_today(&mut self) {
        self.today = local_today();
    }

    pub fn title(&self) -> String {
        format!("{} {}", month_name(self.month), self.year)
    }

    pub fn header_label(&self) -> String {
        match self.mode {
            CalendarMode::Month => self.title(),
            CalendarMode::Year => {
                let start = self.year_page;
                let end = start + 11;
                format!("{} – {}", start, end.min(MAX_YEAR))
            }
        }
    }

    pub fn selected_label(&self) -> String {
        format_full_date(self.selected)
    }

    pub fn prev_month(&mut self) {
        let (year, month) = shift_month(self.year, self.month, -1);
        self.year = year;
        self.month = month;
        self.year_page = year_page_for(year);
    }

    pub fn next_month(&mut self) {
        let (year, month) = shift_month(self.year, self.month, 1);
        self.year = year;
        self.month = month;
        self.year_page = year_page_for(year);
    }

    pub fn prev_year(&mut self) {
        let (year, month) = shift_month(self.year, self.month, -12);
        self.year = year;
        self.month = month;
        self.year_page = year_page_for(year);
    }

    pub fn next_year(&mut self) {
        let (year, month) = shift_month(self.year, self.month, 12);
        self.year = year;
        self.month = month;
        self.year_page = year_page_for(year);
    }

    pub fn prev_page(&mut self) {
        let candidate = self.year_page - 12;
        if candidate >= MIN_YEAR {
            self.year_page = candidate;
        }
    }

    pub fn next_page(&mut self) {
        let candidate = self.year_page + 12;
        if candidate <= MAX_YEAR {
            self.year_page = candidate;
        }
    }

    pub fn toggle_mode(&mut self) {
        self.mode = match self.mode {
            CalendarMode::Month => {
                self.year_page = year_page_for(self.year);
                CalendarMode::Year
            }
            CalendarMode::Year => CalendarMode::Month,
        };
    }

    pub fn select_year(&mut self, year: i32) {
        let year = year.clamp(MIN_YEAR, MAX_YEAR);
        self.year = year;
        self.year_page = year_page_for(year);
        self.mode = CalendarMode::Month;
    }

    /// Select a date. Selecting a day from an adjacent month also navigates
    /// the displayed month so the selection stays visible.
    pub fn select_date(&mut self, date: NaiveDate) {
        self.selected = date;
        self.year = date.year();
        self.month = date.month();
        self.year_page = year_page_for(date.year());
        self.mode = CalendarMode::Month;
    }

    /// Return to today's local date and the month view.
    pub fn go_today(&mut self, today: NaiveDate) {
        self.today = today;
        self.selected = today;
        self.year = today.year();
        self.month = today.month();
        self.year_page = year_page_for(today.year());
        self.mode = CalendarMode::Month;
    }

    pub fn today_button(&mut self) {
        self.go_today(local_today());
    }

    /// The 42 dates (six Monday-first weeks) displayed for the current month,
    /// including the leading/trailing days from adjacent months.
    pub fn month_cells(&self) -> [NaiveDate; 42] {
        let first = NaiveDate::from_ymd_opt(self.year.clamp(MIN_YEAR, MAX_YEAR), self.month, 1)
            .unwrap_or_else(|| NaiveDate::from_ymd_opt(2000, 1, 1).unwrap());
        let offset = first.weekday().num_days_from_monday() as u64;
        let start = first.checked_sub_days(Days::new(offset)).unwrap_or(first);
        std::array::from_fn(|i| start.checked_add_days(Days::new(i as u64)).unwrap_or(start))
    }

    /// The twelve years in the year-picker page. Years beyond 9999 are blank.
    pub fn year_cells(&self) -> [Option<i32>; 12] {
        std::array::from_fn(|i| {
            let year = self.year_page + i as i32;
            (year <= MAX_YEAR).then_some(year)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, Weekday};

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn month_shifts_cross_year_boundaries() {
        assert_eq!(shift_month(2026, 1, -1), (2025, 12));
        assert_eq!(shift_month(2026, 12, 1), (2027, 1));
        assert_eq!(shift_month(2024, 2, 12), (2025, 2));
        assert_eq!(shift_month(2024, 2, -12), (2023, 2));
        assert_eq!(shift_month(2026, 6, 0), (2026, 6));
    }

    #[test]
    fn month_shifts_clamp_without_panicking() {
        assert_eq!(shift_month(1, 1, -1), (1, 1));
        assert_eq!(shift_month(1, 1, -100), (1, 1));
        assert_eq!(shift_month(9999, 12, 1), (9999, 12));
        assert_eq!(shift_month(9999, 12, 100), (9999, 12));
    }

    #[test]
    fn month_grid_starts_on_monday_and_covers_the_month() {
        // 2026-01-01 is a Thursday, so the grid starts Monday 2025-12-29.
        let state = CalendarState::new(date(2026, 1, 1));
        let cells = state.month_cells();
        assert_eq!(cells[0], date(2025, 12, 29));
        assert_eq!(cells[0].weekday(), Weekday::Mon);
        assert!(cells.contains(&date(2026, 1, 1)));
        assert!(cells.contains(&date(2026, 1, 31)));
        assert_eq!(cells[41], date(2026, 2, 8));

        // 2024-02-01 is a Thursday: leap February has 29 days.
        let leap = CalendarState::new(date(2024, 2, 1));
        let cells = leap.month_cells();
        assert_eq!(cells[0], date(2024, 1, 29));
        assert!(cells.contains(&date(2024, 2, 29)));
        assert_eq!(
            cells
                .iter()
                .filter(|d| d.year() == 2024 && d.month() == 2)
                .count(),
            29
        );
        for pair in cells.windows(2) {
            assert_eq!(pair[0].succ_opt(), Some(pair[1]));
        }
    }

    #[test]
    fn month_grid_handles_year_boundary_and_monday_first_month() {
        // 2024-01-01 was a Monday, so no leading days from December are shown.
        let state = CalendarState::new(date(2024, 1, 1));
        let cells = state.month_cells();
        assert_eq!(cells[0], date(2024, 1, 1));
        assert_eq!(cells[30], date(2024, 1, 31));
        assert_eq!(cells[31], date(2024, 2, 1));
    }

    #[test]
    fn navigation_across_year_boundary_keeps_selection() {
        let mut state = CalendarState::new(date(2026, 12, 17));
        state.next_month();
        assert_eq!((state.year, state.month), (2027, 1));
        assert_eq!(state.title(), "January 2027");
        assert_eq!(state.selected, date(2026, 12, 17));

        state.prev_year();
        assert_eq!((state.year, state.month), (2026, 1));
        state.prev_month();
        assert_eq!((state.year, state.month), (2025, 12));

        state.next_year();
        assert_eq!((state.year, state.month), (2026, 12));
    }

    #[test]
    fn selecting_a_date_navigates_to_its_month() {
        let mut state = CalendarState::new(date(2026, 12, 17));
        state.select_date(date(2027, 1, 2));
        assert_eq!((state.year, state.month), (2027, 1));
        assert_eq!(state.selected, date(2027, 1, 2));
        assert_eq!(state.selected_label(), "Saturday, 2 January 2027");
        assert_eq!(state.mode, CalendarMode::Month);
    }

    #[test]
    fn today_button_uses_supplied_local_date() {
        let mut state = CalendarState::new(date(2026, 12, 17));
        state.next_month();
        state.toggle_mode();
        assert_eq!(state.mode, CalendarMode::Year);
        let local = date(2027, 3, 1);
        state.go_today(local);
        assert_eq!(state.selected, local);
        assert_eq!(state.today, local);
        assert_eq!((state.year, state.month), (2027, 3));
        assert_eq!(state.mode, CalendarMode::Month);
    }

    #[test]
    fn local_today_matches_local_clock_date() {
        assert_eq!(local_today(), Local::now().date_naive());
    }

    #[test]
    fn year_view_pages_and_selection() {
        let mut state = CalendarState::new(date(2026, 12, 17));
        state.toggle_mode();
        assert_eq!(state.mode, CalendarMode::Year);
        assert_eq!(state.year_page, 2017);
        assert_eq!(state.header_label(), "2017 – 2028");
        let cells = state.year_cells();
        assert_eq!(cells[0], Some(2017));
        assert_eq!(cells[11], Some(2028));
        assert!(cells.contains(&Some(2026)));

        state.next_page();
        assert_eq!(state.year_page, 2029);
        state.prev_page();
        assert_eq!(state.year_page, 2017);
        state.prev_page();
        assert_eq!(state.year_page, 2005);

        state.select_year(2024);
        assert_eq!(state.mode, CalendarMode::Month);
        assert_eq!(state.year, 2024);
        assert_eq!(state.month, 12);
        assert_eq!(state.year_page, 2017);
        assert_eq!(state.header_label(), "December 2024");

        state.toggle_mode();
        state.select_year(2028);
        assert_eq!(state.mode, CalendarMode::Month);
        assert_eq!(state.year, 2028);

        // Paging clamps at the first and last twelve-year pages.
        let mut first = CalendarState::new(date(5, 1, 1));
        first.toggle_mode();
        assert_eq!(first.year_page, 1);
        first.prev_page();
        assert_eq!(first.year_page, 1);
        let mut last = CalendarState::new(date(9990, 1, 1));
        last.toggle_mode();
        assert_eq!(last.year_page, 9985);
        last.next_page();
        assert_eq!(last.year_page, 9997);
        last.next_page();
        assert_eq!(last.year_page, 9997);
        assert_eq!(last.year_cells()[2], Some(9999));
        assert_eq!(last.year_cells()[3], None);
    }

    #[test]
    fn date_formatting_is_readable() {
        assert_eq!(
            format_full_date(date(2024, 2, 29)),
            "Thursday, 29 February 2024"
        );
        assert_eq!(
            format_full_date(date(2026, 12, 17)),
            "Thursday, 17 December 2026"
        );
        assert_eq!(WEEKDAYS[0], "Mo");
        assert_eq!(WEEKDAYS[6], "Su");
    }
}
