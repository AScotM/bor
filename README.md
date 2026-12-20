# Bor — Atmospheric Dynamics Observatory

Bor is a Linux CLI for hourly weather analysis. By default it reads three
days of observations from Nida, Lithuania. It estimates temperature and
sea-level pressure for the next 12 hours. It can also match weather data
to hourly water levels exported by [Laguna](https://github.com/AScotM/laguna).

## Build

Use Rust 1.100 or later, Cargo and a linker. Live queries use the system
curl executable and its HTTPS trust store. The first build downloads the
locked Rust dependencies. CSV analysis works without curl or network access.

```bash
cargo test --locked
cargo build --release --locked
./target/release/bor --help
```

Optional installation for your account

```bash
cargo install --path . --locked
```

## Try a complete offline experiment

From the repository root, run

```bash
./target/release/bor --input examples/nida.csv --laguna examples/juodkrante.csv
```

The two files cover 16–19 December 2026 UTC. Bor pairs 96 hourly Nida weather
readings with 96 Juodkrantė water levels. In this example the 12-hour
validation results favor persistence for both temperature and pressure.
The resulting local forecasts are flat because that model repeats the last value.

| Variable at Nida | Pearson r with Juodkrantė water level |
| --- | ---: |
| Sea-level pressure | 0.57 |
| Wind speed | 0.19 |
| Eastward wind component | 0.67 |
| Northward wind component | 0.65 |

These are simultaneous associations for one short period. Autocorrelation,
shared trends and delays can affect the results. They do not establish that
a weather variable caused a change in water level. Bor does not use these
coefficients to predict water levels.

## Live stations

```bash
./target/release/bor
./target/release/bor --stations
./target/release/bor --station vilniaus-ams
./target/release/bor --station klaipedos-ams --forecast 24
./target/release/bor --station nidos-ams --days 7 --csv weather.csv --json > report.json
```

Meteo LT is the default source. No key is required. The station list is fetched
each time. Use --days 1 through 29, subject to provider availability. The
default range ends at the newest returned station reading. Check the report
time for stale data. An optional --end YYYY-MM-DD requests a completed UTC day
and the preceding days. A failed request produces an error. Bor never silently
substitutes synthetic data.

## Open-Meteo

```bash
./target/release/bor --source open-meteo --station nidos-ams --forecast 24
./target/release/bor --source open-meteo --end 2025-01-16 --days 7
```

Bor resolves the station coordinates through Meteo LT. Open-Meteo returns
gridded model values for that location. Coastal grid cells can differ from
station observations. Live mode splits model history and provider forecasts
at the current UTC hour. Bor trains on the history alone and displays future
provider values in separate Grid columns. Historical mode uses the archive
API and has no separate provider forecast. The local forecasts start one
hour after the last history record. Validation on grid data measures agreement
with that model history.

The public Open-Meteo endpoint is for non-commercial use under its
[terms](https://open-meteo.com/en/terms). See the [forecast](https://open-meteo.com/en/docs)
and [archive](https://open-meteo.com/en/docs/historical-weather-api) documentation.

## Working with CSV and JSON

--csv creates a new history file and refuses to replace an existing file.
--input accepts Bor's exported schema, including the station, source and
attribution columns. See examples/nida.csv for a template. Times are whole
UTC hours. Missing numeric fields may be blank. A CSV defines its own time
range and station. Use --json to print the complete report on stdout.

```bash
./target/release/bor --input weather.csv --forecast 6 --json > replay.json
./target/release/bor --input weather.csv --laguna laguna_forecast_observations.csv
```

For --laguna, provide timestamp_utc and exactly one of water_level_m or
water_level_cm. Use one water station and one reference datum per file.
Bor accepts RFC 3339 offsets and normalizes them to UTC. Blank levels are
skipped. Only matching UTC hours contribute. Pair counts are separate for
each variable. Fewer than three pairs or a constant series gives null.
Meteorological direction describes where the wind comes from. Bor converts
speed and direction to signed eastward and northward components.

## Measurements and models

- Units are °C, hPa, percent humidity, m/s, degrees and mm of precipitation.
  Meteo LT dew point uses the Magnus approximation over water. Open-Meteo
  supplies its own dew point. The direction average uses non-calm readings
  and circular statistics, so 350° and 10° average to north.
- The six-hour temperature mean, three-hour pressure change and six-point
  pressure regression slope describe recent trends. Precipitation sums
  cover measured hours only. Missing timestamps are counted independently
  of blank fields.
- The anomaly score compares the newest temperature or pressure with
  the preceding 8–24 hours. --sigma 3 flags an absolute z-score of at least
  three. Undefined scores appear as n/a or null.
- Each forecast uses the latest uninterrupted hourly run for that variable.
  A gap ends the run. There is no interpolation. Fewer than 11 consecutive
  points gives no forecast for that variable.
- Candidate models are last-value persistence, a six-hour mean, exponential
  smoothing with alpha 0.3 and least-squares linear regression. The first
  three give constant forecasts. Linear trends can extrapolate poorly.
- Rolling validation uses up to 72 forecast origins, with 8–24 past hours
  per fit. Requested horizons range from 1 to 48 hours. Short histories
  reduce the validation horizon to leave at least three origins. The report
  shows the actual horizon. Longer forecast leads then remain unvalidated.
- Each model is scored on the same origin and lead pairs. The lowest RMSE
  wins, with MAE as a tie-breaker. Bias is actual minus predicted. Pairs
  overlap and are not independent samples. Scores are used for selection
  and do not provide an independent test of future accuracy.

**Experimental use only.** Follow official forecasts and warnings for safety
decisions. Anomaly flags are statistical, not meteorological warnings.

## Maintenance and licensing

The application and offline tests live in src/main.rs. Edit options for
CLI defaults, Model::predict for model formulas and outlook for validation.
Run cargo fmt --check and cargo test --locked after changes. Exit codes
are 0 for success, 1 for runtime errors and 2 for invalid arguments.

The source code uses GNU GPL version 3. See LICENSE.

Data source for both example files is the Lithuanian Hydrometeorological
Service under the Ministry of Environment (LHMT). Data was retrieved on
20 December 2026 from [Meteo LT](https://api.meteo.lt/), using Nidos AMS
and Juodkrantės VMS. Hourly values were selected and converted to CSV.
Dew point was calculated for Nida. Water levels remain in centimetres.
The sample data and derived comparison table are shared under
[CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/).

Optional model data is from [Open-Meteo](https://open-meteo.com/) under
[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). Retain source
attribution when redistributing data.
