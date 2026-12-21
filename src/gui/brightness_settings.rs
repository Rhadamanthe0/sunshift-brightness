use crate::calculator::{next_sample_time, SolarSchedule};
use crate::config::{Location, SsbConfig};
use crate::controller::Message;
use crate::gui::app::{save_config, AppState, Page, SPACING};
use chrono::{Duration, DurationRound, TimeZone};
use egui_plot::{uniform_grid_spacer, GridInput, GridMark, Line, Plot, PlotBounds};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use validator::Validate;

pub struct BrightnessSettingsPage {
    brightness_day: u32,
    brightness_night: u32,
    transition_mins: u32,
    sunrise_offset_mins: i32,
    sunset_offset_mins: i32,
    plot: Option<PlotData>,
    preview_error: Option<PreviewFailure>,
}

struct PreviewFailure {
    message: String,
    attempted_at: Instant,
    brightness_day: u32,
    brightness_night: u32,
    transition_mins: u32,
    sunrise_offset_mins: i32,
    sunset_offset_mins: i32,
    location: Location,
}

impl PreviewFailure {
    fn should_retry(&self, config: &SsbConfig) -> bool {
        self.attempted_at.elapsed() >= std::time::Duration::from_secs(60)
            || config.location != Some(self.location)
            || config.brightness_day != self.brightness_day
            || config.brightness_night != self.brightness_night
            || config.transition_mins != self.transition_mins
            || config.sunrise_offset_mins != self.sunrise_offset_mins
            || config.sunset_offset_mins != self.sunset_offset_mins
    }
}

struct PlotData {
    points: Vec<[f64; 2]>,
    generated_at: SystemTime,
    brightness_day: u32,
    brightness_night: u32,
    transition_mins: u32,
    sunrise_offset_mins: i32,
    sunset_offset_mins: i32,
    location: Location,
}

impl PlotData {
    fn is_stale(&self, config: &SsbConfig) -> bool {
        if config
            .location
            .is_some_and(|location| location != self.location)
        {
            return true;
        }
        if config.brightness_day != self.brightness_day
            || config.brightness_night != self.brightness_night
            || config.transition_mins != self.transition_mins
            || config.sunrise_offset_mins != self.sunrise_offset_mins
            || config.sunset_offset_mins != self.sunset_offset_mins
        {
            return true;
        }
        match SystemTime::now().duration_since(self.generated_at) {
            Ok(age) => age >= std::time::Duration::from_secs(6 * 60),
            Err(_) => true,
        }
    }
}

impl BrightnessSettingsPage {
    pub fn from_config(config: &SsbConfig) -> Self {
        Self {
            brightness_day: config.brightness_day,
            brightness_night: config.brightness_night,
            transition_mins: config.transition_mins,
            sunrise_offset_mins: config.sunrise_offset_mins,
            sunset_offset_mins: config.sunset_offset_mins,
            plot: None,
            preview_error: None,
        }
    }

    fn copy_to_config(&self, config: &mut SsbConfig) {
        config.brightness_night = self.brightness_night;
        config.brightness_day = self.brightness_day;
        config.transition_mins = self.transition_mins;
        config.sunrise_offset_mins = self.sunrise_offset_mins;
        config.sunset_offset_mins = self.sunset_offset_mins;
        assert!(config.validate().is_ok())
    }
}

impl Page for BrightnessSettingsPage {
    fn render(&mut self, ui: &mut egui::Ui, app_state: &mut AppState) {
        egui::Grid::new("brightness_settings")
            .num_columns(2)
            .show(ui, |ui| {

                ui.label("Day Brightness");
                ui.add(egui::Slider::new(&mut self.brightness_day, 0u32..=100u32).suffix("%"));
                ui.end_row();

                ui.label("Night Brightness");
                ui.add(egui::Slider::new(&mut self.brightness_night, 0u32..=100u32).suffix("%"));
                ui.end_row();

                ui.label("Transition Minutes").on_hover_text("How long it takes to transition between day and night brightness at sunset/sunrise");
                ui.add(egui::Slider::new(&mut self.transition_mins, 0u32..=360u32).suffix("min"));
                ui.end_row();

                ui.label("Sunrise Advance").on_hover_text("Minutes to shift the morning transition earlier (positive) or later (negative) than the actual sunrise");
                ui.add(egui::Slider::new(&mut self.sunrise_offset_mins, -180i32..=180i32).suffix("min"));
                ui.end_row();

                ui.label("Sunset Advance").on_hover_text("Minutes to shift the evening transition earlier (positive) or later (negative) than the actual sunset");
                ui.add(egui::Slider::new(&mut self.sunset_offset_mins, -180i32..=180i32).suffix("min"));
                ui.end_row();

            });
        ui.add_space(SPACING);
        ui.with_layout(egui::Layout::left_to_right(egui::Align::LEFT), |ui| {
            if ui.button("Apply").clicked() {
                let mut config = app_state.config.write().unwrap();
                self.copy_to_config(&mut config);
                app_state
                    .controller
                    .send(Message::Refresh("Brightness change"))
                    .unwrap();
            }
            if ui.button("Save").clicked() {
                let mut config = app_state.config.write().unwrap();
                let mut updated = config.clone();
                self.copy_to_config(&mut updated);
                if save_config(&updated, &app_state.transitions) {
                    *config = updated;
                    app_state
                        .controller
                        .send(Message::Refresh("Brightness change"))
                        .unwrap();
                }
            };
        });

        ui.add_space(SPACING);
        self.render_plot(ui, app_state);
    }
}

const LINE_NAME: &str = "Brightness";

impl BrightnessSettingsPage {
    fn render_plot(&mut self, ui: &mut egui::Ui, app_state: &mut AppState) {
        let config = app_state.config.read().unwrap();

        if let Some(location) = config.location {
            let plot_stale = self.plot.as_ref().is_none_or(|plot| plot.is_stale(&config));
            let failure_blocks = self
                .preview_error
                .as_ref()
                .is_some_and(|failure| !failure.should_retry(&config));
            if plot_stale && !failure_blocks {
                let brightness_day = config.brightness_day;
                let brightness_night = config.brightness_night;
                let transition_mins = config.transition_mins;
                let sunrise_offset_mins = config.sunrise_offset_mins;
                let sunset_offset_mins = config.sunset_offset_mins;
                match generate_plot_data(
                    location,
                    brightness_day,
                    brightness_night,
                    transition_mins,
                    sunrise_offset_mins,
                    sunset_offset_mins,
                ) {
                    Ok(plot) => {
                        self.plot = Some(plot);
                        self.preview_error = None;
                    }
                    Err(error) => {
                        log::error!("Unable to calculate solar preview: {error:#}");
                        self.plot = None;
                        self.preview_error = Some(PreviewFailure {
                            message: format!("{error:#}"),
                            attempted_at: Instant::now(),
                            brightness_day,
                            brightness_night,
                            transition_mins,
                            sunrise_offset_mins,
                            sunset_offset_mins,
                            location,
                        });
                    }
                }
            }
        }

        if let Some(failure) = &self.preview_error {
            ui.separator();
            ui.add_space(SPACING);
            ui.label(
                egui::RichText::new(format!(
                    "Unable to calculate solar preview: {}",
                    failure.message
                ))
                .color(egui::Color32::RED),
            );
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs(60));
        } else if let Some(plot) = &self.plot {
            ui.separator();
            ui.add_space(SPACING);

            let first = plot.points.first().unwrap()[0];
            let last = plot.points.last().unwrap()[0];
            let line = Line::new(plot.points.clone())
                .name(LINE_NAME)
                .highlight(true);

            Plot::new("brightness_curve")
                .allow_drag(false)
                .allow_zoom(false)
                .allow_scroll(false)
                .y_grid_spacer(uniform_grid_spacer(|_| [100.0, 20.0, 10.0]))
                .y_axis_formatter(|val, _, _| format!("{}%", val))
                .x_grid_spacer(x_grid_spacer)
                .label_formatter(|name, point| {
                    if name == LINE_NAME {
                        format!("{}\nBrightness {}%", convert_time(point.x), point.y)
                    } else {
                        String::new()
                    }
                })
                .x_axis_formatter(|val, _, _| convert_time(val))
                .show(ui, |plot_ui| {
                    plot_ui.set_plot_bounds(PlotBounds::from_min_max([first, -5.0], [last, 105.0]));
                    plot_ui.line(line)
                });
        }
    }
}

fn convert_time(time: f64) -> String {
    let time = chrono::Local.timestamp_opt(time as i64, 0).unwrap();
    time.format("%I:%M %P").to_string()
}

const HOURS: i64 = 6;

// spaces the x-axis hourly
fn x_grid_spacer(input: GridInput) -> Vec<GridMark> {
    let min_unix = input.bounds.0 as i64;
    let max_unix = input.bounds.1 as i64;
    let min_local = chrono::Local.timestamp_opt(min_unix, 0).unwrap();
    let lowest_whole_hour = min_local.duration_trunc(Duration::hours(HOURS)).unwrap();

    let mut output = Vec::new();
    let hours_unix = HOURS * 3600;

    let mut rounded_unix = lowest_whole_hour.timestamp();
    while rounded_unix < max_unix {
        if rounded_unix >= min_unix {
            output.push(GridMark {
                value: rounded_unix as f64,
                step_size: hours_unix as f64,
            });
        }
        rounded_unix += hours_unix;
    }
    output
}

fn generate_plot_data(
    location: Location,
    brightness_day: u32,
    brightness_night: u32,
    transition_mins: u32,
    sunrise_offset_mins: i32,
    sunset_offset_mins: i32,
) -> anyhow::Result<PlotData> {
    log::debug!("Generating plot...");
    let timer_start = Instant::now();

    let now = SystemTime::now();
    let Ok(elapsed) = now.duration_since(UNIX_EPOCH) else {
        anyhow::bail!("System clock is before 1970, so solar times cannot be calculated");
    };
    let epoch_now = elapsed.as_secs() as i64;
    let graph_start = epoch_now - 2 * 3600;
    let graph_end = epoch_now + 22 * 3600;

    let schedule = SolarSchedule::new(
        location,
        graph_start,
        graph_end,
        sunrise_offset_mins,
        sunset_offset_mins,
    )?;
    let mut points = Vec::new();
    let mut current = graph_start;

    while current <= graph_end {
        let brightness =
            schedule.calculate(brightness_day, brightness_night, transition_mins, current);
        let next_time = next_sample_time(current, brightness.expiry_time, graph_end);

        // Add some extra points in the "flat" zone to allow cursor to snap to the line
        // This is a bit of a hack, assuming if expiry is greater than 30 minutes,
        // to be completely accurate we would need to look ahead at the next calculation.
        if next_time - current > 1800 {
            for second in num::range_step(current, next_time, 240) {
                points.push([second as f64, brightness.brightness as f64]);
            }
        } else {
            points.push([current as f64, brightness.brightness as f64]);
        }

        if current == graph_end {
            break;
        }
        current = next_sample_time(current, brightness.expiry_time, graph_end);
    }

    log::debug!(
        "Plot took {:?} {} points",
        timer_start.elapsed(),
        points.len()
    );

    Ok(PlotData {
        points,
        generated_at: now,
        brightness_day,
        brightness_night,
        transition_mins,
        sunrise_offset_mins,
        sunset_offset_mins,
        location,
    })
}
