// SPDX-License-Identifier: GPL-3.0-only
//! Bor — hourly atmospheric analysis. All timestamps are UTC.
use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeDelta, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Time = NaiveDateTime;
const LHMT: &str =
    "Lithuanian Hydrometeorological Service (LHMT) https://api.meteo.lt/ CC BY-SA 4.0";
const OPEN: &str = "Open-Meteo https://open-meteo.com/ CC BY 4.0";
const STATIONS: &str = "https://api.meteo.lt/v1/stations";
const HELP: &str = "Bor 1.0.0 — Atmospheric Dynamics Observatory
Usage: bor [OPTIONS]

  --stations             List Lithuanian weather stations
  --station CODE         Station code (default nidos-ams)
  --source NAME          meteo (station) or open-meteo (model grid)
  --days N               History in days, 1..29 (default 3)
  --end YYYY-MM-DD       Last complete UTC date, for historical analysis
  --input FILE           Read a Bor CSV locally instead of using an API
  --laguna FILE          Correlate with a Laguna observations CSV by UTC hour
  --forecast N           Forecast horizon in hours, 1..48 (default 12)
  --sigma N              Rolling anomaly threshold (default 3)
  --csv FILE             Save hourly history to a new file
  --json                 Print the full report as JSON
  -h, --help             Show options
  -V, --version          Print version";

#[derive(Debug)]
struct Options {
    station: String,
    source: String,
    days: i64,
    end: Option<NaiveDate>,
    forecast: usize,
    sigma: f64,
    stations: bool,
    json: bool,
    input: Option<PathBuf>,
    csv: Option<PathBuf>,
    laguna: Option<PathBuf>,
}

fn options(mut args: impl Iterator<Item = String>) -> Result<Options> {
    let mut o = Options {
        station: "nidos-ams".into(),
        source: "meteo".into(),
        days: 3,
        end: None,
        forecast: 12,
        sigma: 3.,
        stations: false,
        json: false,
        input: None,
        csv: None,
        laguna: None,
    };
    let mut remote = false;
    while let Some(flag) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        if matches!(flag.as_str(), "--station" | "--source" | "--days" | "--end") {
            remote = true;
        }
        match flag.as_str() {
            "--stations" => o.stations = true,
            "--station" => o.station = value()?,
            "--source" => o.source = value()?,
            "--days" => o.days = value()?.parse()?,
            "--end" => o.end = Some(value()?.parse()?),
            "--forecast" => o.forecast = value()?.parse()?,
            "--sigma" => o.sigma = value()?.parse()?,
            "--input" => o.input = Some(value()?.into()),
            "--laguna" => o.laguna = Some(value()?.into()),
            "--csv" => o.csv = Some(value()?.into()),
            "--json" => o.json = true,
            _ => return Err(format!("unknown option {flag}").into()),
        }
    }
    if !matches!(o.source.as_str(), "meteo" | "open-meteo") {
        return Err("unknown source".into());
    }
    if o.station.is_empty()
        || !o
            .station
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("invalid station code".into());
    }
    if !(1..=29).contains(&o.days)
        || !(1..=48).contains(&o.forecast)
        || !o.sigma.is_finite()
        || o.sigma <= 0.
    {
        return Err("days must be 1..29, forecast 1..48 and sigma positive".into());
    }
    if o.input.is_some() && (remote || o.stations) {
        return Err("CSV input uses its own station and time range".into());
    }
    if o.stations && (o.csv.is_some() || o.laguna.is_some()) {
        return Err("station listing cannot export or join observations".into());
    }
    if let Some(end) = o.end {
        if end >= Utc::now().date_naive() || end.year() < 1940 {
            return Err("choose a completed date from 1940 onward".into());
        }
    }
    Ok(o)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Reading {
    timestamp_utc: Time,
    station: String,
    source: String,
    temperature_c: Option<f64>,
    pressure_hpa: Option<f64>,
    humidity_pct: Option<f64>,
    wind_ms: Option<f64>,
    direction_deg: Option<f64>,
    gust_ms: Option<f64>,
    precipitation_mm: Option<f64>,
    dew_point_c: Option<f64>,
    attribution: String,
}

fn parse_time(s: &str) -> Result<Time> {
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(t.naive_utc());
    }
    for format in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(t) = Time::parse_from_str(s, format) {
            return Ok(t);
        }
    }
    Err(format!("invalid timestamp {s:?}").into())
}

fn dew_point(temp: Option<f64>, humidity: Option<f64>) -> Option<f64> {
    let (t, rh) = (temp?, humidity?);
    if rh <= 0. || rh > 100. || !(-80.0..=60.0).contains(&t) {
        return None;
    }
    let gamma = (rh / 100.).ln() + 17.62 * t / (243.12 + t);
    Some(243.12 * gamma / (17.62 - gamma))
}

fn check_history(rows: &mut [Reading]) -> Result<()> {
    rows.sort_by_key(|r| r.timestamp_utc);
    let first = rows.first().ok_or("no data returned")?;
    for r in rows.iter() {
        let t = r.timestamp_utc;
        if !(1900..=9998).contains(&t.year()) {
            return Err("invalid year".into());
        }
        if t.minute() != 0 || t.second() != 0 || t.nanosecond() != 0 {
            return Err("expected whole UTC hours".into());
        }
        if r.station != first.station || r.source != first.source {
            return Err("mixed stations or sources".into());
        }
        let values = [
            r.temperature_c,
            r.pressure_hpa,
            r.humidity_pct,
            r.wind_ms,
            r.direction_deg,
            r.gust_ms,
            r.precipitation_mm,
            r.dew_point_c,
        ];
        if values.iter().flatten().any(|v| !v.is_finite())
            || r.humidity_pct.is_some_and(|x| !(0.0..=100.0).contains(&x))
            || r.direction_deg.is_some_and(|x| !(0.0..=360.0).contains(&x))
            || [r.wind_ms, r.gust_ms, r.precipitation_mm]
                .iter()
                .flatten()
                .any(|x| *x < 0.)
            || r.pressure_hpa.is_some_and(|x| x <= 0.)
        {
            return Err(format!("invalid measurement at {t}").into());
        }
    }
    if rows
        .windows(2)
        .any(|p| p[0].timestamp_utc == p[1].timestamp_utc)
    {
        return Err("duplicate UTC hour".into());
    }
    Ok(())
}

// curl performs HTTPS with the system trust store. Arguments never pass through a shell.
fn get(url: &str) -> Result<Value> {
    let result = Command::new("curl")
        .args([
            "-q",
            "--fail",
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--connect-timeout",
            "10",
            "--max-time",
            "30",
            "--retry",
            "1",
            "--",
            url,
        ])
        .output()
        .map_err(|e| format!("could not start curl: {e}"))?;
    if !result.status.success() {
        return Err(format!("{url}: {}", String::from_utf8_lossy(&result.stderr).trim()).into());
    }
    let data: Value = serde_json::from_slice(&result.stdout)?;
    if let Some(reason) = data["reason"].as_str() {
        return Err(reason.to_owned().into());
    }
    Ok(data)
}

fn meteo_rows(data: &Value, code: &str) -> Result<Vec<Reading>> {
    if data["station"]["code"].as_str() != Some(code) {
        return Err("station mismatch".into());
    }
    let mut rows = Vec::new();
    for r in data["observations"]
        .as_array()
        .ok_or("missing observations")?
    {
        let temp = r["airTemperature"].as_f64();
        let rh = r["relativeHumidity"].as_f64();
        rows.push(Reading {
            timestamp_utc: parse_time(
                r["observationTimeUtc"]
                    .as_str()
                    .ok_or("missing station time")?,
            )?,
            station: code.into(),
            source: "meteo".into(),
            temperature_c: temp,
            pressure_hpa: r["seaLevelPressure"].as_f64(),
            humidity_pct: rh,
            wind_ms: r["windSpeed"].as_f64(),
            direction_deg: r["windDirection"].as_f64(),
            gust_ms: r["windGust"].as_f64(),
            precipitation_mm: r["precipitation"].as_f64(),
            dew_point_c: dew_point(temp, rh),
            attribution: LHMT.into(),
        });
    }
    Ok(rows)
}

fn station_history(o: &Options) -> Result<Vec<Reading>> {
    let base = format!("{STATIONS}/{}/observations", o.station);
    let mut rows = Vec::new();
    let end = if let Some(date) = o.end {
        date.and_hms_opt(23, 0, 0).unwrap()
    } else {
        rows = meteo_rows(&get(&format!("{base}/latest"))?, &o.station)?;
        rows.iter()
            .map(|r| r.timestamp_utc)
            .max()
            .ok_or("no recent readings")?
    };
    let start = end - TimeDelta::hours(o.days * 24 - 1);
    let mut day = start.date();
    while day <= end.date() {
        if !rows.iter().any(|r| {
            r.timestamp_utc.date() == day
                && r.timestamp_utc <= start.max(day.and_hms_opt(0, 0, 0).unwrap())
        }) {
            let mut more = meteo_rows(&get(&format!("{base}/{day}"))?, &o.station)?;
            rows.retain(|r| r.timestamp_utc.date() != day);
            rows.append(&mut more);
        }
        day += TimeDelta::days(1);
    }
    rows.retain(|r| r.timestamp_utc >= start && r.timestamp_utc <= end);
    Ok(rows)
}

fn grid_rows(data: &Value, code: &str) -> Result<Vec<Reading>> {
    let h = &data["hourly"];
    let times = h["time"].as_array().ok_or("missing hourly model data")?;
    let mut rows = Vec::new();
    for (i, t) in times.iter().enumerate() {
        let field = |key: &str| h[key][i].as_f64();
        rows.push(Reading {
            timestamp_utc: parse_time(t.as_str().ok_or("bad model time")?)?,
            station: code.into(),
            source: "open-meteo".into(),
            attribution: format!("{OPEN}, station coordinates via {LHMT}"),
            temperature_c: field("temperature_2m"),
            humidity_pct: field("relative_humidity_2m"),
            pressure_hpa: field("pressure_msl"),
            wind_ms: field("wind_speed_10m"),
            direction_deg: field("wind_direction_10m"),
            gust_ms: field("wind_gusts_10m"),
            precipitation_mm: field("precipitation"),
            dew_point_c: field("dew_point_2m"),
        });
    }
    Ok(rows)
}

fn grid_history(o: &Options) -> Result<(Vec<Reading>, Vec<Reading>)> {
    let station = get(&format!("{STATIONS}/{}", o.station))?;
    let coords = &station["coordinates"];
    let lat = coords["latitude"].as_f64().ok_or("no latitude")?;
    let lon = coords["longitude"].as_f64().ok_or("no longitude")?;
    let variables = "temperature_2m,relative_humidity_2m,pressure_msl,wind_speed_10m,wind_direction_10m,wind_gusts_10m,precipitation,dew_point_2m";
    let query = format!(
        "latitude={lat}&longitude={lon}&hourly={variables}&wind_speed_unit=ms&timezone=GMT"
    );
    let (url, end) = if let Some(day) = o.end {
        let start = day - TimeDelta::days(o.days - 1);
        (
            format!(
                "https://archive-api.open-meteo.com/v1/archive?{query}&start_date={start}&end_date={day}"
            ),
            day.and_hms_opt(23, 0, 0).unwrap(),
        )
    } else {
        let now = Utc::now();
        let end = now
            .naive_utc()
            .date()
            .and_hms_opt(now.hour(), 0, 0)
            .unwrap();
        (
            format!(
                "https://api.open-meteo.com/v1/forecast?{query}&past_days={}&forecast_days=3",
                o.days
            ),
            end,
        )
    };
    let rows = grid_rows(&get(&url)?, &o.station)?;
    let start = end - TimeDelta::hours(o.days * 24 - 1);
    let (past, future): (Vec<_>, Vec<_>) = rows
        .into_iter()
        .filter(|r| {
            r.timestamp_utc >= start && r.timestamp_utc <= end + TimeDelta::hours(o.forecast as i64)
        })
        .partition(|r| r.timestamp_utc <= end);
    Ok((past, future))
}

fn read_csv(path: &Path) -> Result<Vec<Reading>> {
    let mut rows = Vec::new();
    for record in csv::Reader::from_path(path)?.deserialize() {
        let mut r: Reading = record?;
        if r.dew_point_c.is_none() {
            r.dew_point_c = dew_point(r.temperature_c, r.humidity_pct)
        }
        rows.push(r)
    }
    Ok(rows)
}

fn write_csv(path: &Path, rows: &[Reading]) -> Result<()> {
    let file = fs::File::create_new(path)?;
    let mut writer = csv::Writer::from_writer(file);
    for r in rows {
        writer.serialize(r)?
    }
    writer.flush()?;
    Ok(())
}

// Statistics use complete pairs only. Constant series have no Pearson coefficient.
fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len() as f64
}

fn deviation(values: &[f64]) -> f64 {
    let m = mean(values);
    (values.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (values.len() - 1) as f64).sqrt()
}

fn correlation(pairs: &[(f64, f64)]) -> Value {
    let n = pairs.len();
    if n < 3 {
        return json!({"pairs":n,"r":null});
    }
    let (xs, ys): (Vec<_>, Vec<_>) = pairs.iter().copied().unzip();
    let (x, y) = (mean(&xs), mean(&ys));
    let covariance = pairs.iter().map(|(a, b)| (a - x) * (b - y)).sum::<f64>();
    let scale = deviation(&xs) * deviation(&ys) * (n - 1) as f64;
    let r = (scale > 1e-12).then(|| (covariance / scale).clamp(-1., 1.));
    json!({"pairs":n,"r":r})
}

fn mean_direction(degrees: &[f64]) -> Option<f64> {
    let (mut x, mut y) = (0., 0.);
    for angle in degrees {
        let (sin, cos) = angle.to_radians().sin_cos();
        x += cos;
        y += sin;
    }
    if x.hypot(y) < 1e-9 {
        return None;
    }
    Some(y.atan2(x).to_degrees().rem_euclid(360.) % 360.)
}

fn slope(values: &[f64]) -> f64 {
    let midpoint = (values.len() - 1) as f64 / 2.;
    let mut numerator = 0.;
    let mut denominator = 0.;
    for (i, y) in values.iter().enumerate() {
        let x = i as f64 - midpoint;
        numerator += x * y;
        denominator += x * x;
    }
    numerator / denominator
}

fn moving(values: &[f64], window: usize) -> f64 {
    mean(&values[values.len().saturating_sub(window)..])
}

fn smooth(values: &[f64]) -> f64 {
    values[1..]
        .iter()
        .fold(values[0], |prev, y| 0.3 * y + 0.7 * prev)
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Model {
    Persistence,
    MovingAverage,
    Exponential,
    Linear,
}
const MODELS: [Model; 4] = [
    Model::Persistence,
    Model::MovingAverage,
    Model::Exponential,
    Model::Linear,
];

impl Model {
    fn predict(self, history: &[f64], lead: usize) -> f64 {
        match self {
            Self::Persistence => history[history.len() - 1],
            Self::MovingAverage => moving(history, 6),
            Self::Exponential => smooth(history),
            Self::Linear => {
                mean(history) + slope(history) * ((history.len() - 1) as f64 / 2. + lead as f64)
            }
        }
    }
}
#[derive(Serialize, Debug)]
struct Score {
    model: Model,
    samples: usize,
    mae: f64,
    rmse: f64,
    bias: f64,
}

#[derive(Serialize, Debug)]
struct Outlook {
    model: Model,
    validation_hours: usize,
    scores: Vec<Score>,
    values: Vec<f64>,
}

// Forecast only the most recent uninterrupted run. Missing hours must never
// turn into one-hour steps by accident.
fn recent(rows: &[Reading], field: fn(&Reading) -> Option<f64>) -> Vec<f64> {
    let mut values = Vec::new();
    let mut expected = rows.last().unwrap().timestamp_utc;
    for r in rows.iter().rev() {
        if r.timestamp_utc != expected {
            break;
        }
        let Some(value) = field(r) else { break };
        values.push(value);
        expected -= TimeDelta::hours(1);
    }
    values.reverse();
    values
}

fn outlook(values: &[f64], hours: usize) -> Option<Outlook> {
    // Reserve at least eight initial samples and three forecast origins.
    if values.len() < 11 {
        return None;
    }
    let horizon = hours.min(values.len() - 10);
    let last_origin = values.len() - horizon;
    let first_origin = 8.max(last_origin.saturating_sub(71));
    let mut scores = Vec::new();
    for model in MODELS {
        let mut errors = Vec::new();
        for origin in first_origin..=last_origin {
            let train = &values[origin.saturating_sub(24)..origin];
            for lead in 1..=horizon {
                errors.push(values[origin + lead - 1] - model.predict(train, lead));
            }
        }
        let n = errors.len();
        scores.push(Score {
            model,
            samples: n,
            bias: mean(&errors),
            mae: errors.iter().map(|x| x.abs()).sum::<f64>() / n as f64,
            rmse: (errors.iter().map(|x| x * x).sum::<f64>() / n as f64).sqrt(),
        });
    }
    scores.sort_by(|a, b| a.rmse.total_cmp(&b.rmse).then(a.mae.total_cmp(&b.mae)));
    let model = scores[0].model;
    let train = &values[values.len().saturating_sub(24)..];
    let values = (1..=hours).map(|h| model.predict(train, h)).collect();
    Some(Outlook {
        model,
        validation_hours: horizon,
        scores,
        values,
    })
}

fn anomaly(values: &[f64], sigma: f64) -> Option<Value> {
    if values.len() < 9 {
        return None;
    }
    let (now, past) = values.split_last()?;
    let baseline = &past[past.len().saturating_sub(24)..];
    let sd = deviation(baseline);
    if sd < 1e-10 {
        return None;
    }
    let z = (now - mean(baseline)) / sd;
    Some(json!({"z":z,"flagged":z.abs()>=sigma,"baseline_hours":baseline.len()}))
}

fn water_correlations(path: &Path, rows: &[Reading]) -> Result<Value> {
    let mut reader = csv::Reader::from_path(path)?;
    let columns = reader.headers()?.clone();
    let index = |name: &str| {
        columns
            .iter()
            .position(|v| v == name)
            .ok_or_else(|| format!("Laguna CSV is missing {name}"))
    };
    let time = index("timestamp_utc")?;
    let metres = index("water_level_m").ok();
    let cm = index("water_level_cm").ok();
    if metres.is_some() == cm.is_some() {
        return Err("select one water level column in metres or centimetres".into());
    }
    let col = metres.or(cm).unwrap();
    let station = columns.iter().position(|s| s == "station");
    let mut code = None;
    let mut water = BTreeMap::new();
    for record in reader.records() {
        let row = record?;
        if let Some(i) = station {
            if code.as_deref().is_some_and(|s| s != &row[i]) {
                return Err("mixed Laguna stations".into());
            }
            code = Some(row[i].to_owned());
        }
        if row[col].trim().is_empty() {
            continue;
        }
        let level = row[col].parse::<f64>()? / if cm.is_some() { 100. } else { 1. };
        if !level.is_finite() {
            return Err("nonfinite water level".into());
        }
        if water.insert(parse_time(&row[time])?, level).is_some() {
            return Err("duplicate Laguna timestamp".into());
        }
    }
    let mut pressure = Vec::new();
    let mut wind = Vec::new();
    let mut east = Vec::new();
    let mut north = Vec::new();
    for r in rows {
        let Some(&v) = water.get(&r.timestamp_utc) else {
            continue;
        };
        if let Some(p) = r.pressure_hpa {
            pressure.push((p, v))
        }
        if let Some(speed) = r.wind_ms {
            wind.push((speed, v));
            if let Some(direction) = r.direction_deg {
                let (sin, cos) = direction.to_radians().sin_cos();
                east.push((-speed * sin, v));
                north.push((-speed * cos, v));
            }
        }
    }
    Ok(
        json!({"station":code,"pressure":correlation(&pressure),"wind_speed":correlation(&wind),
 "eastward_wind":correlation(&east),"northward_wind":correlation(&north)}),
    )
}

fn analyse(rows: &[Reading], future: &[Reading], o: &Options) -> Result<Value> {
    let latest = rows.last().unwrap();
    let temp = recent(rows, |r| r.temperature_c);
    let pressure = recent(rows, |r| r.pressure_hpa);
    if temp.is_empty()
        && pressure.is_empty()
        && !rows
            .iter()
            .any(|r| r.temperature_c.is_some() || r.pressure_hpa.is_some())
    {
        return Err("no usable temperature or pressure data".into());
    }
    let directions: Vec<_> = rows
        .iter()
        .filter(|r| r.wind_ms.is_some_and(|v| v > 0.))
        .filter_map(|r| r.direction_deg)
        .collect();
    let paired: Vec<_> = rows
        .iter()
        .filter_map(|r| Some((r.temperature_c?, r.pressure_hpa?)))
        .collect();
    let p3 =
        (pressure.len() >= 4).then(|| pressure[pressure.len() - 1] - pressure[pressure.len() - 4]);
    let rates = (pressure.len() >= 6).then(|| slope(&pressure[pressure.len() - 6..]));
    let water = o
        .laguna
        .as_ref()
        .map(|p| water_correlations(p, rows))
        .transpose()?;
    let times: Vec<_> = (1..=o.forecast)
        .map(|hour| latest.timestamp_utc + TimeDelta::hours(hour as i64))
        .collect();
    let rain: Vec<_> = rows.iter().filter_map(|r| r.precipitation_mm).collect();
    let span = (latest.timestamp_utc - rows[0].timestamp_utc).num_hours() + 1;
    Ok(json!({
        "tool": "Bor",
        "version": env!("CARGO_PKG_VERSION"),
        "latest": latest,
        "first_utc": rows[0].timestamp_utc,
        "records": rows.len(),
        "missing_hours": span - rows.len() as i64,
        "temperature_run_hours": temp.len(),
        "pressure_run_hours": pressure.len(),
        "temperature_mean_6h_c": (temp.len() >= 6).then(|| moving(&temp, 6)),
        "pressure_change_3h_hpa": p3,
        "pressure_trend_6h_hpa_per_hour": rates,
        "mean_wind_direction_deg": mean_direction(&directions),
        "precipitation_hours": rain.len(),
        "precipitation_sum_mm": (!rain.is_empty()).then(|| rain.iter().sum::<f64>()),
        "temperature_pressure": correlation(&paired),
        "laguna": water,
        "anomalies": {
            "sigma": o.sigma,
            "temperature": anomaly(&temp, o.sigma),
            "pressure": anomaly(&pressure, o.sigma)
        },
        "forecast": {
            "timestamp_utc": times,
            "temperature_c": outlook(&temp, o.forecast),
            "pressure_hpa": outlook(&pressure, o.forecast)
        },
        "provider_forecast": future,
        "experimental": true
    }))
}

fn number(v: &Value) -> String {
    v.as_f64()
        .map_or_else(|| "n/a".into(), |x| format!("{x:.2}"))
}

fn display(out: &mut impl Write, r: &Value) -> Result<()> {
    let now = &r["latest"];
    writeln!(
        out,
        "Bor 1.0   {}   {} UTC   {}",
        now["station"].as_str().unwrap(),
        now["timestamp_utc"].as_str().unwrap(),
        now["source"].as_str().unwrap()
    )?;
    writeln!(
        out,
        "{} readings   {} missing hours",
        r["records"], r["missing_hours"]
    )?;
    writeln!(
        out,
        "\nTemperature  {} °C   Dew point {} °C   Humidity {} %",
        number(&now["temperature_c"]),
        number(&now["dew_point_c"]),
        number(&now["humidity_pct"])
    )?;
    writeln!(
        out,
        "Pressure     {} hPa   3h change {} hPa   6h slope {} hPa/h",
        number(&now["pressure_hpa"]),
        number(&r["pressure_change_3h_hpa"]),
        number(&r["pressure_trend_6h_hpa_per_hour"])
    )?;
    writeln!(
        out,
        "Wind         {} m/s from {}°   Gust {} m/s   Circular mean {}°",
        number(&now["wind_ms"]),
        number(&now["direction_deg"]),
        number(&now["gust_ms"]),
        number(&r["mean_wind_direction_deg"])
    )?;
    writeln!(
        out,
        "Precip.      {} mm latest   {} mm across {} measured hours",
        number(&now["precipitation_mm"]),
        number(&r["precipitation_sum_mm"]),
        r["precipitation_hours"]
    )?;
    writeln!(
        out,
        "6h mean      {} °C   Temperature vs pressure r = {}",
        number(&r["temperature_mean_6h_c"]),
        number(&r["temperature_pressure"]["r"])
    )?;
    for name in ["temperature", "pressure"] {
        let a = &r["anomalies"][name];
        let flag = if a["flagged"] == true {
            "  ANOMALY"
        } else {
            ""
        };
        writeln!(out, "{name:12} z = {}{flag}", number(&a["z"]))?;
    }
    if let Some(water) = r["laguna"].as_object() {
        writeln!(
            out,
            "\nLaguna  {}   Pearson r at matching UTC hours",
            water["station"]
        )?;
        for field in ["pressure", "wind_speed", "eastward_wind", "northward_wind"] {
            writeln!(
                out,
                "{field:16} {:>7}   {} pairs",
                number(&water[field]["r"]),
                water[field]["pairs"]
            )?;
        }
    }
    let forecast = &r["forecast"];
    for name in ["temperature_c", "pressure_hpa"] {
        let item = &forecast[name];
        if item.is_null() {
            writeln!(
                out,
                "\n{name} forecast unavailable (need 11 contiguous hours)"
            )?;
            continue;
        }
        writeln!(
            out,
            "\n{name}   selected {}   validation horizon {} h",
            item["model"].as_str().unwrap(),
            item["validation_hours"]
        )?;
        writeln!(out, "Model               MAE     RMSE     Bias    Pairs")?;
        for score in item["scores"].as_array().unwrap() {
            writeln!(
                out,
                "{:<16} {:>7}  {:>7}  {:>7}    {}",
                score["model"].as_str().unwrap(),
                number(&score["mae"]),
                number(&score["rmse"]),
                number(&score["bias"]),
                score["samples"]
            )?;
        }
    }
    let grid = r["provider_forecast"].as_array().unwrap();
    writeln!(
        out,
        "\nUTC                 Bor °C    Bor hPa    {}",
        if grid.is_empty() {
            ""
        } else {
            "Grid °C   Grid hPa"
        }
    )?;
    for (i, t) in forecast["timestamp_utc"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        write!(
            out,
            "{:<18} {:>8} {:>10}",
            &t.as_str().unwrap()[..16],
            number(&forecast["temperature_c"]["values"][i]),
            number(&forecast["pressure_hpa"]["values"][i])
        )?;
        if let Some(row) = grid.iter().find(|row| &row["timestamp_utc"] == t) {
            write!(
                out,
                " {:>10} {:>10}",
                number(&row["temperature_c"]),
                number(&row["pressure_hpa"])
            )?;
        }
        writeln!(out)?;
    }
    writeln!(
        out,
        "\n{}\nExperimental forecasts. Use official weather warnings.",
        now["attribution"].as_str().unwrap()
    )?;
    Ok(())
}

fn run(o: Options) -> Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    if o.stations {
        let data = get(STATIONS)?;
        if o.json {
            serde_json::to_writer_pretty(&mut out, &json!({"stations":data,"attribution":LHMT}))?;
            writeln!(out)?
        } else {
            for station in data.as_array().ok_or("invalid station list")? {
                writeln!(
                    out,
                    "{:<32} {}",
                    station["code"].as_str().unwrap_or("?"),
                    station["name"].as_str().unwrap_or("?")
                )?;
            }
            writeln!(out, "{LHMT}")?;
        }
    } else {
        let (mut rows, future) = if let Some(path) = &o.input {
            (read_csv(path)?, vec![])
        } else if o.source == "meteo" {
            (station_history(&o)?, vec![])
        } else {
            grid_history(&o)?
        };
        check_history(&mut rows)?;
        let report = analyse(&rows, &future, &o)?;
        if let Some(path) = &o.csv {
            write_csv(path, &rows)?
        }
        if o.json {
            serde_json::to_writer_pretty(&mut out, &report)?;
            writeln!(out)?
        } else {
            display(&mut out, &report)?
        }
    }
    out.flush()?;
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("bor {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let o = match options(args.into_iter()) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("bor: {e}\nTry bor --help");
            return ExitCode::from(2);
        }
    };
    match run(o) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("bor: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn args(text: &str) -> Result<Options> {
        options(text.split_whitespace().map(str::to_owned))
    }
    fn sample() -> Vec<Reading> {
        read_csv(Path::new("examples/nida.csv")).unwrap()
    }

    #[test]
    fn defaults_to_nida() {
        let o = args("").unwrap();
        assert_eq!(o.station, "nidos-ams");
        assert_eq!(o.forecast, 12);
    }
    #[test]
    fn invalid_inputs() {
        for flags in [
            "--forecast 0",
            "--days 30",
            "--source bad",
            "--sigma NaN",
            "--input a --days 1",
            "--station ../a",
            "--end bad",
        ] {
            assert!(args(flags).is_err(), "{flags}");
        }
    }
    #[test]
    fn times_are_utc() {
        assert_eq!(
            parse_time("2026-12-19T13:00:00+02:00").unwrap(),
            parse_time("2026-12-19 11:00:00").unwrap()
        );
    }
    #[test]
    fn north_wraps() {
        let angle = mean_direction(&[350., 10.]).unwrap();
        assert!(angle < 1e-8 || angle > 359.99999);
        assert!(mean_direction(&[90., 270.]).is_none());
    }
    #[test]
    fn humidity_boundaries() {
        assert!((dew_point(Some(20.), Some(100.)).unwrap() - 20.).abs() < 1e-9);
        assert!(dew_point(Some(1.), Some(0.)).is_none());
    }
    #[test]
    fn trends() {
        assert_eq!(slope(&[10., 9., 8.]), -1.);
        assert_eq!(moving(&[2., 4., 6.], 2), 5.);
        assert!((smooth(&[2., 4.]) - 2.6).abs() < 1e-10);
    }
    #[test]
    fn pearson() {
        let result = correlation(&[(1., 3.), (2., 2.), (3., 1.)]);
        assert_eq!(result["r"], -1.);
        assert!(correlation(&[(1., 1.); 5])["r"].is_null());
    }
    #[test]
    fn excludes_current_from_baseline() {
        let result = anomaly(&[1., 2., 1., 2., 1., 2., 1., 2., 40.], 3.).unwrap();
        assert_eq!(result["flagged"], true);
        assert!(anomaly(&[1.; 10], 3.).is_none());
    }
    #[test]
    fn validation_and_fit() {
        let data: Vec<_> = (0..60).map(f64::from).collect();
        let p = outlook(&data, 12).unwrap();
        assert_eq!(p.model, Model::Linear);
        assert_eq!(p.scores[0].rmse, 0.);
        assert_eq!(p.values[0], 60.);
        assert_eq!(p.scores[0].samples, 41 * 12);
        let persistence = p
            .scores
            .iter()
            .find(|s| s.model == Model::Persistence)
            .unwrap();
        assert_eq!(persistence.bias, 6.5);
    }
    #[test]
    fn short_history() {
        assert!(outlook(&[1.; 10], 24).is_none());
        let p = outlook(&[1.; 12], 24).unwrap();
        assert_eq!(p.validation_hours, 2);
        assert_eq!(p.values.len(), 24);
    }
    #[test]
    fn incomplete_station_record() {
        let data = json!({"station":{"code":"a"},"observations":[{"observationTimeUtc":"2026-12-01 01:00:00","airTemperature":0.0}]});
        assert!(meteo_rows(&data, "b").is_err());
        let row = meteo_rows(&data, "a").unwrap();
        assert_eq!(row[0].temperature_c, Some(0.));
        assert!(row[0].pressure_hpa.is_none());
    }
    #[test]
    fn grid_values() {
        let data = json!({"hourly":{"time":["2026-12-01T10:00"],"pressure_msl":[1000.5]}});
        let r = grid_rows(&data, "test").unwrap();
        assert_eq!(r[0].pressure_hpa, Some(1000.5));
        assert!(r[0].wind_ms.is_none());
    }
    #[test]
    fn csv_history() {
        let mut rows = sample();
        check_history(&mut rows).unwrap();
        assert_eq!(rows.len(), 96);
        rows[1].timestamp_utc = rows[0].timestamp_utc;
        assert!(check_history(&mut rows).is_err());
    }
    #[test]
    fn missing_hours_break_series() {
        let mut rows = sample();
        rows.remove(90);
        assert_eq!(recent(&rows, |r| r.pressure_hpa).len(), 5);
        rows.last_mut().unwrap().temperature_c = None;
        assert!(recent(&rows, |r| r.temperature_c).is_empty());
    }
    #[test]
    fn lagoon_matches() {
        let result = water_correlations(Path::new("examples/juodkrante.csv"), &sample()).unwrap();
        assert_eq!(result["pressure"]["pairs"], 96);
        assert!((result["pressure"]["r"].as_f64().unwrap() - 0.57).abs() < 0.01);
    }
    #[test]
    fn refuses_overwrite() {
        let path = Path::new("examples/nida.csv");
        assert!(write_csv(path, &sample()).is_err());
    }
    #[test]
    fn future_separate_from_local_fit() {
        let o = args("--forecast 24").unwrap();
        let rows = sample();
        let r = analyse(&rows, &[], &o).unwrap();
        let mut future = rows.last().unwrap().clone();
        future.timestamp_utc += TimeDelta::hours(1);
        future.temperature_c = Some(54.);
        let second = analyse(&rows, &[future], &o).unwrap();
        assert_eq!(r["forecast"], second["forecast"]);
        assert_eq!(r["forecast"]["timestamp_utc"][0], "2026-12-20T00:00:00");
    }
}
