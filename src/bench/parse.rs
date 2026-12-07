//! Parsers for benchmark harness outputs: Google Benchmark JSON, Catch2 XML, nanobench JSON,
//! and temper custom JSON.

use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use serde_json::Value;

use super::Sample;
use crate::config::BenchHarness;

/// Parses raw harness output into per-repetition samples and an optional harness version string.
pub fn parse(
    harness: BenchHarness,
    text: &str,
    executable: &str,
) -> Result<(Vec<Sample>, Option<String>), String> {
    match harness {
        BenchHarness::GoogleBenchmark => parse_google_benchmark(text, executable),
        BenchHarness::Catch2 => parse_catch2_xml(text, executable),
        BenchHarness::Nanobench => parse_nanobench_json(text, executable),
        BenchHarness::Custom => parse_custom_json(text, executable),
    }
}

/// The per-repetition rows of a Google Benchmark JSON document, with `real_time` in
/// nanoseconds; aggregate rows (mean, median, stddev, cv) are left out.
pub fn parse_google_benchmark(
    text: &str,
    executable: &str,
) -> Result<(Vec<Sample>, Option<String>), String> {
    let json: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let rows = json["benchmarks"].as_array().ok_or("no benchmarks array")?;
    let mut samples = Vec::new();
    for row in rows.iter().filter(|r| r["run_type"] == "iteration") {
        let name = row["run_name"].as_str().or(row["name"].as_str());
        let (Some(name), Some(time)) = (name, row["real_time"].as_f64()) else {
            return Err(format!("row without run_name or real_time: {row}"));
        };
        let scale = unit_scale(row["time_unit"].as_str().unwrap_or("ns"))?;
        samples.push(Sample {
            benchmark: name.to_owned(),
            executable: executable.to_owned(),
            real_time_ns: time * scale,
        });
    }
    let version = json["context"]["library_version"]
        .as_str()
        .map(str::to_owned);
    Ok((samples, version))
}

/// Parses Catch2 v2/v3 XML reporter output (`--reporter xml`), reading each
/// `<BenchmarkResults name="...">` element's `<mean value="..."/>` (in nanoseconds).
pub fn parse_catch2_xml(
    text: &str,
    executable: &str,
) -> Result<(Vec<Sample>, Option<String>), String> {
    let mut reader = Reader::from_str(text);
    let mut saw_root = false;
    let mut version = None;
    let mut current_bench: Option<(String, Option<f64>)> = None;
    let mut samples = Vec::new();

    loop {
        match reader.read_event().map_err(|e| e.to_string())? {
            Event::Start(e) if matches!(e.name().as_ref(), "Catch2TestRun" | "Catch") => {
                saw_root = true;
                version = xml_attr(&e, "catch2-version");
            }
            Event::Empty(e) if matches!(e.name().as_ref(), "Catch2TestRun" | "Catch") => {
                saw_root = true;
                version = xml_attr(&e, "catch2-version");
            }
            Event::Start(e) if e.name().as_ref() == "BenchmarkResults" => {
                let name = xml_attr(&e, "name")
                    .filter(|s| !s.is_empty())
                    .ok_or("BenchmarkResults missing name attribute")?;
                current_bench = Some((name, None));
            }
            Event::Start(e) | Event::Empty(e) if e.name().as_ref() == "mean" => {
                if let Some((ref name, ref mut mean_ns)) = current_bench {
                    let raw = xml_attr(&e, "value").ok_or_else(|| {
                        format!("BenchmarkResults '{name}' mean element missing value attribute")
                    })?;
                    let val: f64 = raw.parse().map_err(|_| {
                        format!("BenchmarkResults '{name}' has non-numeric mean value '{raw}'")
                    })?;
                    if !val.is_finite() || val < 0.0 {
                        return Err(format!(
                            "BenchmarkResults '{name}' has invalid mean value '{raw}'"
                        ));
                    }
                    *mean_ns = Some(val);
                }
            }
            Event::End(e) if e.name().as_ref() == "BenchmarkResults" => {
                if let Some((name, mean_ns)) = current_bench.take() {
                    let val = mean_ns.ok_or_else(|| {
                        format!("BenchmarkResults '{name}' missing <mean> element")
                    })?;
                    samples.push(Sample {
                        benchmark: name,
                        executable: executable.to_owned(),
                        real_time_ns: val,
                    });
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    if !saw_root {
        return Err("missing Catch2TestRun root element".into());
    }
    Ok((samples, version))
}

/// Parses `ankerl::nanobench::templates::json()` output.
///
/// Uses per-epoch `measurements` (`elapsed / (iterations * batch)` in seconds → ns) when present,
/// falling back to `median(elapsed)` (seconds → ns).
pub fn parse_nanobench_json(
    text: &str,
    executable: &str,
) -> Result<(Vec<Sample>, Option<String>), String> {
    let json: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let results = json["results"]
        .as_array()
        .ok_or("no results array in nanobench JSON")?;
    let mut samples = Vec::new();
    for row in results {
        let name = row["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("nanobench result missing name: {row}"))?;
        let batch = row["batch"]
            .as_f64()
            .filter(|b| b.is_finite() && *b > 0.0)
            .unwrap_or(1.0);

        if let Some(measurements) = row["measurements"].as_array().filter(|m| !m.is_empty()) {
            for m in measurements {
                let elapsed = m["elapsed"]
                    .as_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .ok_or_else(|| {
                        format!("nanobench '{name}' measurement missing valid elapsed: {m}")
                    })?;
                let iterations = m["iterations"]
                    .as_f64()
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .ok_or_else(|| {
                        format!("nanobench '{name}' measurement missing positive iterations: {m}")
                    })?;
                let real_time_ns = (elapsed / (iterations * batch)) * 1e9;
                samples.push(Sample {
                    benchmark: name.to_owned(),
                    executable: executable.to_owned(),
                    real_time_ns,
                });
            }
        } else if let Some(median_s) = row["median(elapsed)"]
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)
        {
            samples.push(Sample {
                benchmark: name.to_owned(),
                executable: executable.to_owned(),
                real_time_ns: median_s * 1e9,
            });
        } else {
            return Err(format!(
                "nanobench result '{name}' has neither measurements nor median(elapsed)"
            ));
        }
    }
    Ok((samples, None))
}

/// Parses temper custom benchmark JSON.
///
/// Accepts either `{"version": "...", "benchmarks": [...]}` or a bare JSON array `[...]`.
/// Each entry has `"name"` plus `"time_ns"`, `"samples_ns"`, or `"time"`/`"samples"` with
/// optional `"unit"` (`"ns"`, `"us"`, `"ms"`, `"s"`; default `"ns"`).
pub fn parse_custom_json(
    text: &str,
    executable: &str,
) -> Result<(Vec<Sample>, Option<String>), String> {
    let json: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let (rows, version) = match &json {
        Value::Array(arr) => (arr.as_slice(), None),
        Value::Object(obj) => {
            let arr = obj
                .get("benchmarks")
                .and_then(Value::as_array)
                .ok_or("custom JSON object missing 'benchmarks' array")?;
            let version = obj
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_owned);
            (arr.as_slice(), version)
        }
        _ => return Err("expected JSON object with 'benchmarks' array or a JSON array".into()),
    };

    let mut samples = Vec::new();
    for row in rows {
        let name = row["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("benchmark entry missing non-empty 'name': {row}"))?;

        if let Some(t) = row.get("time_ns") {
            let ns = valid_time(t, name, "time_ns")?;
            samples.push(Sample {
                benchmark: name.to_owned(),
                executable: executable.to_owned(),
                real_time_ns: ns,
            });
        } else if let Some(arr) = row.get("samples_ns") {
            let list = arr.as_array().filter(|a| !a.is_empty()).ok_or_else(|| {
                format!("benchmark '{name}' 'samples_ns' must be a non-empty array")
            })?;
            for item in list {
                let ns = valid_time(item, name, "samples_ns")?;
                samples.push(Sample {
                    benchmark: name.to_owned(),
                    executable: executable.to_owned(),
                    real_time_ns: ns,
                });
            }
        } else if let Some(t) = row.get("time") {
            let scale = unit_scale(row["unit"].as_str().unwrap_or("ns"))?;
            let val = valid_time(t, name, "time")?;
            samples.push(Sample {
                benchmark: name.to_owned(),
                executable: executable.to_owned(),
                real_time_ns: val * scale,
            });
        } else if let Some(arr) = row.get("samples") {
            let scale = unit_scale(row["unit"].as_str().unwrap_or("ns"))?;
            let list = arr
                .as_array()
                .filter(|a| !a.is_empty())
                .ok_or_else(|| format!("benchmark '{name}' 'samples' must be a non-empty array"))?;
            for item in list {
                let val = valid_time(item, name, "samples")?;
                samples.push(Sample {
                    benchmark: name.to_owned(),
                    executable: executable.to_owned(),
                    real_time_ns: val * scale,
                });
            }
        } else {
            return Err(format!(
                "benchmark '{name}' missing timing field ('time_ns', 'samples_ns', 'time', or 'samples')"
            ));
        }
    }
    Ok((samples, version))
}

fn valid_time(value: &Value, name: &str, field: &str) -> Result<f64, String> {
    value
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .ok_or_else(|| format!("benchmark '{name}' has invalid {field} value: {value}"))
}

fn unit_scale(unit: &str) -> Result<f64, String> {
    match unit {
        "ns" => Ok(1.0),
        "us" => Ok(1e3),
        "ms" => Ok(1e6),
        "s" => Ok(1e9),
        other => Err(format!("unknown time unit '{other}'")),
    }
}

fn xml_attr(e: &BytesStart<'_>, name: &str) -> Option<String> {
    e.try_get_attribute(name).ok().flatten().and_then(|a| {
        a.normalized_value(XmlVersion::Implicit1_0)
            .ok()
            .map(|v| v.into_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_catch2_v3_xml() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Catch2TestRun name="bench" rng-seed="42" xml-format-version="3" catch2-version="3.7.1">
  <TestCase name="math">
    <BenchmarkResults name="sum/64" samples="100" resamples="100000" iterations="1" clockResolution="15.0" estimatedDuration="1000">
      <mean value="42.5" lowerBound="40.0" upperBound="45.0" ci="0.95"/>
      <standardDeviation value="1.2" lowerBound="1.0" upperBound="1.5" ci="0.95"/>
    </BenchmarkResults>
    <BenchmarkResults name="sum/4096" samples="100" resamples="100000" iterations="1" clockResolution="15.0" estimatedDuration="5000">
      <mean value="2100.0" lowerBound="2050.0" upperBound="2150.0" ci="0.95"/>
    </BenchmarkResults>
  </TestCase>
</Catch2TestRun>"#;

        let (samples, version) = parse(BenchHarness::Catch2, xml, "catch_bench").unwrap();
        assert_eq!(version.as_deref(), Some("3.7.1"));
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].benchmark, "sum/64");
        assert_eq!(samples[0].executable, "catch_bench");
        assert!((samples[0].real_time_ns - 42.5).abs() < 1e-9);
        assert_eq!(samples[1].benchmark, "sum/4096");
        assert!((samples[1].real_time_ns - 2100.0).abs() < 1e-9);
    }

    #[test]
    fn catch2_rejects_non_catch2_xml() {
        let err = parse(BenchHarness::Catch2, "<other/>", "b").unwrap_err();
        assert!(err.contains("Catch2TestRun"), "unexpected error: {err}");
    }

    #[test]
    fn parses_nanobench_json_measurements_and_median_fallback() {
        let json = r#"{
          "results": [
            {
              "name": "hash/64",
              "batch": 2,
              "median(elapsed)": 0.000001,
              "measurements": [
                { "iterations": 1000, "elapsed": 0.002 },
                { "iterations": 1000, "elapsed": 0.004 }
              ]
            },
            {
              "name": "median_only",
              "median(elapsed)": 0.0000025
            }
          ]
        }"#;

        let (samples, version) = parse(BenchHarness::Nanobench, json, "nano_bench").unwrap();
        assert_eq!(version, None);
        assert_eq!(samples.len(), 3);
        // 0.002s / (1000 * 2) = 1e-6 s = 1000 ns
        assert_eq!(samples[0].benchmark, "hash/64");
        assert!((samples[0].real_time_ns - 1000.0).abs() < 1e-6);
        assert!((samples[1].real_time_ns - 2000.0).abs() < 1e-6);
        assert_eq!(samples[2].benchmark, "median_only");
        assert!((samples[2].real_time_ns - 2500.0).abs() < 1e-6);
    }

    #[test]
    fn parses_custom_json_object_and_units() {
        let json = r#"{
          "version": "1.2",
          "benchmarks": [
            { "name": "a", "time_ns": 12.5 },
            { "name": "b", "samples_ns": [10.0, 20.0] },
            { "name": "c", "time": 2.5, "unit": "us" },
            { "name": "d", "samples": [1.0, 1.5], "unit": "ms" }
          ]
        }"#;

        let (samples, version) = parse(BenchHarness::Custom, json, "custom_bench").unwrap();
        assert_eq!(version.as_deref(), Some("1.2"));
        assert_eq!(samples.len(), 6);
        assert!((samples[0].real_time_ns - 12.5).abs() < 1e-9);
        assert!((samples[1].real_time_ns - 10.0).abs() < 1e-9);
        assert!((samples[2].real_time_ns - 20.0).abs() < 1e-9);
        assert!((samples[3].real_time_ns - 2500.0).abs() < 1e-9);
        assert!((samples[4].real_time_ns - 1_000_000.0).abs() < 1e-6);
        assert!((samples[5].real_time_ns - 1_500_000.0).abs() < 1e-6);
    }

    #[test]
    fn parses_custom_json_bare_array() {
        let json = r#"[{"name": "op", "time_ns": 99.0}]"#;
        let (samples, version) = parse(BenchHarness::Custom, json, "script").unwrap();
        assert_eq!(version, None);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].benchmark, "op");
        assert!((samples[0].real_time_ns - 99.0).abs() < 1e-9);
    }

    #[test]
    fn custom_json_rejects_negative_or_unknown_unit() {
        let err = parse(BenchHarness::Custom, r#"[{"name":"x","time_ns":-1}]"#, "s").unwrap_err();
        assert!(err.contains("invalid time_ns"), "unexpected: {err}");

        let err = parse(
            BenchHarness::Custom,
            r#"[{"name":"x","time":1,"unit":"min"}]"#,
            "s",
        )
        .unwrap_err();
        assert!(err.contains("unknown time unit"), "unexpected: {err}");
    }
}
