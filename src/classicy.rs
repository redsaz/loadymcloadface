use crate::configuration::Configuration;
use crate::cputime::{self, ProcPidStats};
use crate::har::{Content, Entry, PostData, Record, Request};
use crate::siegeurls::{BodyData, UrlEntry};
use chrono::{DateTime, FixedOffset, SecondsFormat, Utc};
use crossbeam::channel::{bounded, select_biased, tick, Receiver, Sender};
use crossbeam::select;
use csv::Writer;
use log::{debug, log_enabled, Level};
use reqwest::blocking::{Client, Response};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{StatusCode, Url};
use serde::Serialize;
use std::cmp::min;
use std::collections::HashMap;
use std::error::Error;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::thread::scope;
use std::time::{Duration, Instant};

/// When the thar time has this value, the thar logger should shut down.
const TERMINATE_THAR_TIME: i64 = -1234;

fn from_response(resp: Response) -> Result<crate::har::Response, Box<dyn std::error::Error>> {
    let status = resp.status().as_u16() as i32;
    let cookies = vec![];
    let headers: Vec<Record> = resp
        .headers()
        .iter()
        .map(|(k, v)| crate::har::Record {
            name: k.to_string(),
            value: v
                .to_str()
                .unwrap_or_else(|_| "[non-utf-8 bytes]")
                .to_string(),
        })
        .collect();
    let mime_type = headers
        .iter()
        .find(|rec| "Content-Type".eq_ignore_ascii_case(rec.name.as_str()))
        .map(|rec| rec.value.clone())
        .unwrap_or_else(|| "".to_owned());
    let body = resp.bytes()?;
    // For now, we will not decompress the text. But the headers can be used to
    // find the Content-Encoding header and the decompression can still happen.
    // TODO: The rest of this: body.utf8_chunks().
    let content = Content {
            compression: /* TODO: This is something like the bytes saved or somesuch. */ None,
            mime_type,
            text: /* TODO: This is traditionally decompressed. */ None,
            encoding: /* TODO: Should be None if text is valid utf-8, can be "base64" otherwise. */ None,
            size: body.len() as i64 /* the number of unencoded, decompressed bytes. */,
        };
    Ok(crate::har::Response {
        status,
        cookies,
        headers,
        content,
    })
}

struct CallResult {
    url: String,
    status: StatusCode,
    bytes_sent: u64,
    bytes_received: u64,
    /// Timestamp of when the request started.
    timestamp_request_started: DateTime<Utc>,
    /// When the request started.
    request_started_at: Instant,
    // TODO: Can't do this with reqwest (blocking) mode without a custom std::io::read,
    // /// When, in millis since the Unix epoch, the request was fully sent
    // sent_at: Instant,
    /// When the first byte of the response was received.
    receive_started_at: Instant,
    /// When the last byte of the response was received.
    receive_ended_at: Instant,
    // /// The response, only present if asked to capture it.
    // response_data: Option<Response>,
}

struct TotalsSet {
    success: Totals,
    client_fail: Totals,
    server_fail: Totals,
    conn_error: Totals,
}

struct Totals {
    count: u64,
    bytes_up: u64,
    bytes_down: u64,
    elapsed: u64,
    error_count: u64,
    cpu: ProcPidStats,
}

// Rather than these jmeter columns...
// "timeStamp","elapsed","label","responseCode","threadName","success","bytes","allThreads"
// ...We'll make our own of:
/// The result of a call.
#[derive(Debug, Serialize)]
struct Sample {
    /// When, in millis since the Unix epoch UTC, the call completed.
    completed_at_ms: i64,
    /// How long, in millis, the call took to complete. This value, minus the
    /// completed_at_ms value, results in the time the request started.
    duration_ms: u32,
    // TODO: See CallResult for why this can't happen yet.
    // /// How long, in millis, it took to send the request.
    // send_ms: u32,
    // TODO: See CallResult for why this can't happen yet.
    // /// How long, in millis, it took to receive the first byte *after* sending the request
    // /// (that is, this is the time between the request was sent and the reqsponse received.)
    // wait_ms: u32,
    /// How long, in millis, it took to receive the response. (That is, this is the time
    /// after waiting for the first byte and receiving the last byte.)
    receive_ms: u32,
    /// If the call failed or not. 0 is pass, non-zero is fail.
    fail: u8,
    /// The status code of the call response. May be a short error description instead.
    status: String,
    /// The number of bytes sent in the body request.
    bytes_up: u64,
    /// The number of bytes received in the body response.
    bytes_down: u64,
    /// The call that was made: the verb and path.
    call: String,
    /// Used for grouping calls together.
    label: String,
    /// The thread id that made the call.
    thread: String,
}

fn hit_target(
    client: &Client,
    baseurl: &Url,
    headers: HeaderMap,
    url_entry: &UrlEntry,
    timestamp_request_started: DateTime<Utc>,
    request_started_at: Instant,
) -> Result<(CallResult, Option<crate::har::Response>), Box<dyn std::error::Error>> {
    let request_url = baseurl.join(&url_entry.urlpart.clone()).unwrap();
    let method = url_entry.method.clone();
    let req_builder = client.request(method, request_url);

    let mut req_builder = if let Some(content_type) = &url_entry.content_type {
        req_builder.header("Content-Type", content_type)
    } else {
        req_builder
    };

    req_builder = req_builder.headers(headers);

    let (bytes_sent, resp, receive_started_at) = match &url_entry.body {
        BodyData::Content(body) => (
            body.len() as u64,
            req_builder.body(body.clone()).send()?,
            Instant::now(),
        ),
        BodyData::File(path) => {
            let file = std::fs::File::open(path)?;
            (
                file.metadata()?.len(),
                req_builder.body(file).send()?,
                Instant::now(),
            )
        }
        BodyData::None => (0u64, req_builder.send()?, Instant::now()),
    };
    let status = resp.status();
    let url = resp.url().to_string();
    let (response_data, bytes_received) = if url_entry.capture_response {
        let response_data = from_response(resp)?;
        let size = response_data.content.size as u64;
        (Some(response_data), size)
    } else {
        (None::<crate::har::Response>, resp.bytes()?.len() as u64)
    };
    let receive_ended_at = Instant::now();

    Ok((
        CallResult {
            url,
            status,
            bytes_sent,
            bytes_received,
            timestamp_request_started,
            request_started_at,
            receive_started_at,
            receive_ended_at,
        },
        response_data,
    ))
}

fn get_error_short(e: Box<dyn Error>) -> String {
    let mut e = e
        .downcast_ref::<reqwest::Error>()
        .and_then(|e1| e1.source());
    let mut e_candidate = e;
    loop {
        if e_candidate.is_none() {
            break;
        }
        e = e_candidate;
        e_candidate = e.and_then(|e1| e1.source());
    }
    match e {
        Some(e) => {
            let e1 = e.downcast_ref::<std::io::Error>();
            match e1 {
                Some(e1) => e1.kind().to_string(),
                None => e.to_string(),
            }
        }
        None => "conn_error".to_string(),
    }
}

fn create_thar(
    url_entry: &UrlEntry,
    headers: &HeaderMap,
    call_result: CallResult,
    response: crate::har::Response,
) -> Entry {
    let req_headers: Vec<Record> = headers
        .iter()
        .map(|(k, v)| crate::har::Record {
            name: k.to_string(),
            value: v.to_str().unwrap_or("[non-utf8]").to_string(),
        })
        .collect();
    let total_time = call_result
        .receive_ended_at
        .duration_since(call_result.request_started_at)
        .as_millis() as i64;

    let post_data = if url_entry.capture_response {
        let mime_type = (url_entry.content_type)
            .clone()
            .unwrap_or("".to_owned())
            .to_owned();
        let text = match (url_entry.body).clone() {
            BodyData::Content(body) => Some(String::from_utf8(body).unwrap_or_default()),
            BodyData::File(_) => None, // Assumed it will be too big to log
            BodyData::None => None,
        };
        if text.is_some() {
            let text = text.unwrap();
            // TODO: if type is application/x-www-form-urlencoded or multipart/form-data then populate params
            let params = vec![];

            let pd = PostData {
                mime_type,
                text,
                params,
            };
            Some(pd)
        } else {
            None
        }
    } else {
        None
    };

    Entry::new(
        call_result.timestamp_request_started,
        crate::har::Request {
            method: url_entry.method.to_string(),
            url: call_result.url,
            cookies: vec![],
            headers: req_headers,
            post_data,
        },
        response,
        total_time,
    )
}

fn get_headers(
    base_headers: &[String],
    url_entry: &UrlEntry,
) -> Result<HeaderMap, Box<dyn std::error::Error>> {
    let mut headers = HeaderMap::with_capacity(base_headers.len());
    for header in url_entry.content_type.iter().chain(base_headers.iter()) {
        if let Some((name, value)) = header.split_once(':') {
            let name = HeaderName::from_bytes(name.trim().as_bytes())?;
            let value = HeaderValue::from_bytes(value.trim().as_bytes())?;
            headers.append(name, value);
        }
    }
    Ok(headers)
}

fn traffic_user(
    baseurl: Url,
    base_headers: Vec<String>,
    thread_name: String,
    rx: Receiver<Option<UrlEntry>>,
    client: Client,
    result_tx: Sender<Sample>,
    thar_tx: Sender<Entry>,
) -> usize {
    let mut count = 0;
    let mut succeess_count = 0;
    let mut total_bytes = 0;
    let mut total_duration = Duration::ZERO;
    let mut conn_error_count = 0;
    let mut conn_error_duration = Duration::ZERO;

    loop {
        let url_entry = rx.recv().unwrap();
        if url_entry.is_none() {
            // Got the signal to quit
            // (Ideally, this'd be a watch or broadcaster and we'd select
            // between that receiver and the "main" receiver, but this'll do)
            break;
        }
        let url_entry = url_entry.unwrap();
        let timestamp = Utc::now();
        let start = Instant::now();
        let headers = get_headers(&base_headers, &url_entry).unwrap();
        let sample = match hit_target(
            &client,
            &baseurl,
            headers.clone(),
            &url_entry,
            timestamp,
            start,
        ) {
            Result::Ok((result, response)) => {
                let elapsed = start.elapsed();
                total_duration += elapsed;
                count += 1;
                total_bytes += result.bytes_received;
                if result.status.is_success() {
                    succeess_count += 1;
                }

                let sample = Sample {
                    completed_at_ms: (timestamp + elapsed).timestamp_millis(),
                    duration_ms: elapsed.as_millis() as u32,
                    receive_ms: result
                        .receive_ended_at
                        .duration_since(result.receive_started_at)
                        .as_millis() as u32,
                    fail: if result.status.is_success() { 0 } else { 1 },
                    status: result.status.as_str().to_string(),
                    bytes_up: result.bytes_sent,
                    bytes_down: result.bytes_received,
                    call: format!("{} {}", url_entry.method, url_entry.urlpart),
                    label: "".to_string(),
                    thread: thread_name.to_string(),
                };

                if let Some(resp) = response {
                    let thar = create_thar(&url_entry, &headers, result, resp);
                    thar_tx
                        .send(thar)
                        .expect("Attempted to log response but failed.");
                }
                sample
            }
            Result::Err(e) => {
                let kind = get_error_short(e);
                conn_error_count += 1;
                conn_error_duration += start.elapsed();
                let elapsed = start.elapsed();

                Sample {
                    completed_at_ms: (timestamp + elapsed).timestamp_millis(),
                    duration_ms: elapsed.as_millis() as u32,
                    receive_ms: 0,
                    fail: 1,
                    status: format!("error: {}", kind),
                    bytes_up: 0,
                    bytes_down: 0,
                    call: format!("{} {}", url_entry.method, url_entry.urlpart),
                    label: "".to_string(),
                    thread: thread_name.to_string(),
                }
            }
        };
        if let Err(e) = result_tx.send(sample) {
            eprintln!("ERROR: Could not post result: {:?}", e);
        }
    }
    let error_notes = if conn_error_count == 0 {
        "".to_string()
    } else {
        format!(
            " with conn_errors={} total_error_duration_millis={}",
            conn_error_count,
            conn_error_duration.as_millis()
        )
    };
    debug!(
        "Thread made calls={} (success_total={}) total_bytes={} total_duration_millis={}{}",
        count,
        succeess_count,
        total_bytes,
        total_duration.as_millis(),
        error_notes
    );
    count
}

fn logger(results_file: &Path, rx: Receiver<Sample>, stats_tx: Sender<Sample>) {
    let mut csv = Writer::from_path(results_file).unwrap();
    let mut count = 0;
    loop {
        let entry = rx.recv().unwrap();
        if entry.duration_ms == u32::MAX {
            // Got the signal to quit
            // (Ideally, this'd be a watch or broadcaster and we'd select
            // between that receiver and the "main" receiver, but this'll do)
            break;
        }
        count += 1;
        csv.serialize(&entry).unwrap();
        let _ = stats_tx.send(entry);
    }
    csv.flush().unwrap();
    debug!("Logging complete. Received {} entries.", count);
}

fn thar_logger(thar_file: &Path, rx: Receiver<Entry>) {
    // Do not open the responses file until there is actually a response to
    // write (responses do not get written unless asked to be written.)
    let mut writer: Option<BufWriter<File>> = None;

    let mut count = 0;
    loop {
        let thar = rx.recv().unwrap();
        if thar.time == TERMINATE_THAR_TIME {
            // Got the signal to quit
            break;
        }
        count += 1;
        let mut w = writer.get_or_insert_with(|| {
            let file = File::create(thar_file).expect("Could not open responses file for writing.");
            BufWriter::new(file)
        });
        serde_json::to_writer(&mut w, &thar).expect("Could not serialize response.");
        w.write(b"\n").expect("Could not complete response entry.");
    }
    if let Some(mut w) = writer {
        w.flush().unwrap();
    }
    debug!("Response writing complete. Received {} responses.", count);
}

struct Stats {
    report_dt: DateTime<Utc>,
    job_elapsed: Duration,
    iter_elapsed: Duration,
    iter_req_ms_total: u64,
    iter_reqs: u64,
    iter_errs: u64,
    iter_bytes_up: u64,
    iter_bytes_down: u64,
    iter_cores: f32,
}

fn report_stats(stats: &Stats) {
    // Example:
    // 2025-09-08T06:18:01Z 0:00:01 1707req/s 1225ms/req 99.0%err 123KB/s:up 123KB/s:dn 21.0cores

    // Datetime and elapsed job time
    let (h, m, s) = cputime::duration_hms(stats.job_elapsed);
    print!(
        "{} {}:{:02}:{:02}",
        stats.report_dt.to_rfc3339_opts(SecondsFormat::Secs, true),
        h,
        m,
        s
    );

    let iter_ms = stats.iter_elapsed.as_millis() as u64;

    // requests per time period
    let reqs_sec = stats.iter_reqs * 1000 / iter_ms;
    if reqs_sec >= 10_000 {
        // " 10kreq/s"
        print!(" {:3.0}kreq/s", reqs_sec / 1000);
    } else {
        // 9999req/s
        print!(" {:4.0}req/s", reqs_sec);
    }

    // average response time
    let ms_req = if stats.iter_reqs > 0 {
        stats.iter_req_ms_total as f64 / stats.iter_reqs as f64
    } else {
        0f64
    };
    if ms_req >= 1_000_000f64 {
        // " 1000s/req" (yikes if this happens)
        print!(" {:5.0}s/req", ms_req / 1000f64);
    } else if ms_req >= 100_000f64 {
        // 999.9s/req (yikes if this happens)
        print!(" {:5.1}s/req", ms_req / 1000f64);
    } else if ms_req >= 10_000f64 {
        // 99.99s/req
        print!(" {:5.2}s/req", ms_req / 1000f64);
    } else if ms_req < 0.001f64 && ms_req > 0f64 {
        print!(" {:4.0}ns/req", ms_req * 1_000_000f64);
    } else if ms_req < 1f64 && ms_req > 0f64 {
        print!(" {:4.0}μs/req", ms_req * 1000f64);
    } else {
        // 9999ms/req
        print!(" {:4.0}ms/req", ms_req);
    }

    // percentage of calls in error
    let err_perc = if stats.iter_reqs > 0 {
        stats.iter_errs as f64 / stats.iter_reqs as f64 * 100f64
    } else {
        0f64
    };
    if err_perc >= 100f64 {
        // " 100%err"
        print!(" {:4.0}%err", err_perc);
    } else if err_perc >= 9.995f64 {
        // 99.9%err
        print!(" {:4.1}%err", err_perc);
    } else {
        // 9.99%err
        print!(" {:4.2}%err", err_perc);
    }

    // upload rate
    let rate_up_bytes = stats.iter_bytes_up as f64 * 1000f64 / iter_ms as f64;
    if rate_up_bytes >= 100_000_000_000f64 {
        // " 100GB/s:up"
        print!(" {:4.0}GB/s:up", rate_up_bytes / 1_000_000_000f64);
    } else if rate_up_bytes >= 10_000_000_000f64 {
        // 99.9GB/s:up
        print!(" {:4.1}GB/s:up", rate_up_bytes / 1_000_000_000f64);
    } else if rate_up_bytes >= 1_000_000_000f64 {
        // 9.99GB/s:up
        print!(" {:4.2}GB/s:up", rate_up_bytes / 1_000_000_000f64);
    } else if rate_up_bytes >= 100_000_000f64 {
        // " 100MB/s:up"
        print!(" {:4.0}MB/s:up", rate_up_bytes / 1_000_000f64);
    } else if rate_up_bytes >= 10_000_000f64 {
        // 99.9MB/s:up
        print!(" {:4.1}MB/s:up", rate_up_bytes / 1_000_000f64);
    } else if rate_up_bytes >= 1_000_000f64 {
        // 9.99MB/s:up
        print!(" {:4.2}MB/s:up", rate_up_bytes / 1_000_000f64);
    } else if rate_up_bytes >= 100_000f64 {
        // " 100KB/s:up"
        print!(" {:4.0}KB/s:up", rate_up_bytes / 1_000f64);
    } else if rate_up_bytes >= 10_000f64 {
        // 99.9KB/s:up
        print!(" {:4.1}KB/s:up", rate_up_bytes / 1_000f64);
    } else {
        // 99999B/s:up
        print!(" {:5.0}B/s:up", rate_up_bytes);
    }

    // download rate
    let rate_down_bytes = stats.iter_bytes_down as f64 * 1000f64 / iter_ms as f64;
    if rate_down_bytes >= 100_000_000_000f64 {
        // " 100GB/s:dn"
        print!(" {:4.0}GB/s:dn", rate_down_bytes / 1_000_000_000f64);
    } else if rate_down_bytes >= 10_000_000_000f64 {
        // 99.9GB/s:dn
        print!(" {:4.1}GB/s:dn", rate_down_bytes / 1_000_000_000f64);
    } else if rate_down_bytes >= 1_000_000_000f64 {
        // 9.99GB/s:dn
        print!(" {:4.2}GB/s:dn", rate_down_bytes / 1_000_000_000f64);
    } else if rate_down_bytes >= 100_000_000f64 {
        // " 100MB/s:dn"
        print!(" {:4.0}MB/s:dn", rate_down_bytes / 1_000_000f64);
    } else if rate_down_bytes >= 10_000_000f64 {
        // 99.9MB/s:dn
        print!(" {:4.1}MB/s:dn", rate_down_bytes / 1_000_000f64);
    } else if rate_down_bytes >= 1_000_000f64 {
        // 9.99MB/s:dn
        print!(" {:4.2}MB/s:dn", rate_down_bytes / 1_000_000f64);
    } else if rate_down_bytes >= 100_000f64 {
        // " 100KB/s:dn"
        print!(" {:4.0}KB/s:dn", rate_down_bytes / 1_000f64);
    } else if rate_down_bytes >= 10_000f64 {
        // 99.9KB/s:dn
        print!(" {:4.1}KB/s:dn", rate_down_bytes / 1_000f64);
    } else {
        // 99999B/s:dn
        print!(" {:5.0}B/s:dn", rate_down_bytes);
    }

    // cores used
    if stats.iter_cores >= 100f32 {
        // " 100cores"
        println!(" {:4.0}cores", stats.iter_cores);
    } else if stats.iter_cores >= 10f32 {
        // 99.9cores
        println!(" {:4.1}cores", stats.iter_cores);
    } else {
        // 9.99cores
        println!(" {:4.2}cores", stats.iter_cores);
    }
}

fn compute_stats(
    job_cpu: &ProcPidStats,
    iter_counter: Totals,
    latest_success: &Totals,
    latest_client_fail: &Totals,
    latest_server_fail: &Totals,
    latest_conn_error: &Totals,
) -> Totals {
    let now = Utc::now();
    let end_cpu = cputime::cpu();
    let diff_cpu = end_cpu - iter_counter.cpu;
    let iter_runtime = diff_cpu.elapsed;
    // If the time since the previous report was too short, skip this one.
    if iter_runtime.as_millis() < 500 {
        return iter_counter;
    }

    let runtime = end_cpu.elapsed - job_cpu.elapsed;
    let end_error_count =
        latest_client_fail.count + latest_server_fail.count + latest_conn_error.count;
    let end_counter = Totals {
        count: latest_success.count + end_error_count,
        bytes_up: latest_success.bytes_up
            + latest_client_fail.bytes_up
            + latest_server_fail.bytes_up
            + latest_conn_error.bytes_up,
        bytes_down: latest_success.bytes_down
            + latest_client_fail.bytes_down
            + latest_server_fail.bytes_down
            + latest_conn_error.bytes_down,
        elapsed: latest_success.elapsed
            + latest_client_fail.elapsed
            + latest_server_fail.elapsed
            + latest_conn_error.elapsed,
        error_count: end_error_count,
        cpu: end_cpu,
    };
    let num_calls = end_counter.count - iter_counter.count;
    let num_errs = end_counter.error_count - iter_counter.error_count;
    let calls_ms_total = end_counter.elapsed - iter_counter.elapsed;
    let bytes_up = end_counter.bytes_up - iter_counter.bytes_up;
    let bytes_down = end_counter.bytes_down - iter_counter.bytes_down;
    let stats = Stats {
        report_dt: now,
        job_elapsed: runtime,
        iter_elapsed: iter_runtime,
        iter_req_ms_total: calls_ms_total,
        iter_reqs: num_calls,
        iter_errs: num_errs,
        iter_bytes_up: bytes_up,
        iter_bytes_down: bytes_down,
        iter_cores: diff_cpu.cpu_cores(),
    };
    report_stats(&stats);
    end_counter
}

fn stats(liveness_rx: Receiver<()>, sample_rx: Receiver<Sample>, stat_period: Duration) {
    let start_dt = Utc::now();
    let job_cpu = cputime::cpu();
    let mut error_counts: HashMap<String, usize> = HashMap::new();
    let mut counters = TotalsSet {
        success: Totals {
            count: 0,
            bytes_up: 0,
            bytes_down: 0,
            elapsed: 0,
            cpu: ProcPidStats {
                elapsed: Duration::ZERO,
                user: Duration::ZERO,
                system: Duration::ZERO,
            },
            error_count: 0,
        },
        client_fail: Totals {
            count: 0,
            bytes_up: 0,
            bytes_down: 0,
            elapsed: 0,
            cpu: ProcPidStats {
                elapsed: Duration::ZERO,
                user: Duration::ZERO,
                system: Duration::ZERO,
            },
            error_count: 0,
        },
        server_fail: Totals {
            count: 0,
            bytes_up: 0,
            bytes_down: 0,
            elapsed: 0,
            cpu: ProcPidStats {
                elapsed: Duration::ZERO,
                user: Duration::ZERO,
                system: Duration::ZERO,
            },
            error_count: 0,
        },
        conn_error: Totals {
            count: 0,
            bytes_up: 0,
            bytes_down: 0,
            elapsed: 0,
            cpu: ProcPidStats {
                elapsed: Duration::ZERO,
                user: Duration::ZERO,
                system: Duration::ZERO,
            },
            error_count: 0,
        },
    };
    // Combine error and success totals for display
    let mut iter_counter = Totals {
        bytes_up: 0,
        bytes_down: 0,
        count: 0,
        elapsed: 0,
        error_count: 0,
        cpu: job_cpu,
    };

    let ticker = tick(stat_period);
    loop {
        select_biased! {
            recv(ticker) -> _ => {
                // Report stats periodically as the job runs.
                iter_counter = compute_stats(
                    &job_cpu,
                    iter_counter,
                    &counters.success,
                    &counters.client_fail,
                    &counters.server_fail,
                    &counters.conn_error,
                );
                if !error_counts.is_empty() {
                    error_counts
                        .drain()
                        .for_each(|(err, count)| {
                            if count > 1 {
                                eprintln!("{} ({} times)", err, count);
                            } else {
                                eprintln!("{}", err);
                            }
                        });
                }
            },
            recv(sample_rx) -> result => {
                if let Ok(entry) = result{
                    let totals = if entry.status.starts_with("4") {
                        &mut counters.client_fail
                    } else if entry.status.starts_with("5") {
                        &mut counters.server_fail
                    } else if entry.status.starts_with("error:") {
                        let count = error_counts.entry(entry.status).or_insert(0);
                        *count += 1;
                        &mut counters.conn_error
                    } else {
                        &mut counters.success
                    };
                    totals.count += 1;
                    totals
                        .elapsed += entry.duration_ms as u64;
                    totals.bytes_up += entry.bytes_up;
                    totals
                        .bytes_down += entry.bytes_down;
                }
            },
            recv(liveness_rx) -> liveness => {
                if liveness.is_err() {
                    // Report the periodic stats one last time before printing the report.
                    compute_stats(
                        &job_cpu,
                        iter_counter,
                        &counters.success,
                        &counters.client_fail,
                        &counters.server_fail,
                        &counters.conn_error,
                    );
                    if !error_counts.is_empty() {
                        error_counts
                            .drain()
                            .for_each(|(err, count)| {
                                if count > 1 {
                                    eprintln!("{} ({} times)", err, count);
                                } else {
                                    eprintln!("{}", err);
                                }
                            });
                    }
                    break;
                }
            },
        }
    }
    let end_cpu = cputime::cpu();
    let end_dt = Utc::now();
    let total_cpu = end_cpu - job_cpu;
    let total_runtime_sec = total_cpu.elapsed.as_secs_f64();

    fn byte_format(bytes: u64) -> String {
        if bytes < 100_000 {
            format!("{:>8}     bytes", bytes)
        } else if bytes < 100_000_000 {
            format!("{:>12.3} KB", bytes as f64 / 1000_f64)
        } else if bytes < 100_000_000_000 {
            format!("{:>12.3} MB", bytes as f64 / 1_000_000_f64)
        } else if bytes < 100_000_000_000_000 {
            format!("{:>12.3} GB", bytes as f64 / 1_000_000_000_f64)
        } else {
            format!("{:>12.3} TB", bytes as f64 / 1_000_000_000_000_f64)
        }
    }

    fn byte_format_f64(bytes: f64) -> String {
        if bytes < 100_000_f64 {
            format!("{:>12.3} bytes", bytes)
        } else if bytes < 100_000_000_f64 {
            format!("{:>12.3} KB", bytes / 1000_f64)
        } else if bytes < 100_000_000_000_f64 {
            format!("{:>12.3} MB", bytes / 1_000_000_f64)
        } else if bytes < 100_000_000_000_000_f64 {
            format!("{:>12.3} GB", bytes / 1_000_000_000_f64)
        } else {
            format!("{:>12.3} TB", bytes / 1_000_000_000_000_f64)
        }
    }

    // TODO: compute_stats should not output LocalTotals. It should be something that supports the below.
    println!("Results:");
    println!(
        "Started:               {}",
        start_dt.to_rfc3339_opts(SecondsFormat::Secs, true)
    );
    println!(
        "Finished:              {}",
        end_dt.to_rfc3339_opts(SecondsFormat::Secs, true)
    );
    println!(
        "Elapsed time:            {:>12.3} seconds",
        total_runtime_sec
    );
    let total_requests = counters.success.count
        + counters.client_fail.count
        + counters.server_fail.count
        + counters.conn_error.count;
    println!("Total requests:          {:>8}", total_requests);
    println!(
        "Total good requests:     {:>8}     ({:>5.1}%)",
        counters.success.count,
        counters.success.count as f64 / total_requests as f64 * 100f64
    );
    println!(
        "Total 4xx requests:      {:>8}     ({:>5.1}%)",
        counters.client_fail.count,
        counters.client_fail.count as f64 / total_requests as f64 * 100f64
    );
    println!(
        "Total 5xx requests:      {:>8}     ({:>5.1}%)",
        counters.server_fail.count,
        counters.server_fail.count as f64 / total_requests as f64 * 100f64
    );
    println!(
        "Total connection errors: {:>8}     ({:>5.1}%)",
        counters.conn_error.count,
        counters.conn_error.count as f64 / total_requests as f64 * 100f64
    );
    let total_request_sec = (counters.success.elapsed
        + counters.client_fail.elapsed
        + counters.server_fail.elapsed
        + counters.conn_error.elapsed) as f64
        / 1000f64;
    println!(
        "Total request time:      {:>12.3} seconds",
        total_request_sec
    );
    let total_data_up = counters.success.bytes_up
        + counters.client_fail.bytes_up
        + counters.server_fail.bytes_up
        + counters.conn_error.bytes_up;
    println!("Total data uploaded:     {}", byte_format(total_data_up));
    let total_data_down = counters.success.bytes_down
        + counters.client_fail.bytes_down
        + counters.server_fail.bytes_down
        + counters.conn_error.bytes_down;
    println!("Total data downloaded:   {}", byte_format(total_data_down));
    println!(
        "Request rate:            {:>12.3} req/sec",
        total_requests as f64 / total_runtime_sec
    );
    println!(
        "Upload rate:             {}/sec",
        byte_format_f64(total_data_up as f64 / total_runtime_sec)
    );
    println!(
        "Download rate:           {}/sec",
        byte_format_f64(total_data_down as f64 / total_runtime_sec)
    );
    println!(
        "Request concurrency:     {:>12.3}",
        total_request_sec / total_runtime_sec
    );
    println!(
        "Avg request time:        {:>12.3} milliseconds",
        total_request_sec * 1000f64 / total_requests as f64
    );
    println!(
        "CPU used                 {:>12.3} cores",
        (total_cpu.system + total_cpu.user).div_duration_f64(total_cpu.elapsed)
    );
    debug!("Stats complete.");
}

fn wait_for_start(start_at: Option<DateTime<FixedOffset>>, cancel_rx: &Receiver<()>) {
    if let Some(start_at) = start_at {
        let seconds_away = (start_at - Utc::now().fixed_offset()).num_seconds();
        let hours_part = seconds_away / 3600;
        let seconds_part = seconds_away % 3600;
        let minutes_part = seconds_part / 60;
        let seconds_part = seconds_part % 60;
        if hours_part > 0 {
            eprintln!(
                "Starting at {} in {}h{}m{}s.",
                start_at, hours_part, minutes_part, seconds_part
            );
        } else if minutes_part > 0 {
            eprintln!(
                "Starting at {} in {}m{}s.",
                start_at, minutes_part, seconds_part
            );
        } else if seconds_part > 0 {
            eprintln!("Starting at {} in {}s.", start_at, seconds_part);
        } else {
            eprintln!(
                "Scheduled to start at {} (in the past). Starting job NOW.",
                start_at
            );
            return;
        }
        let ms_away = (start_at - Utc::now().fixed_offset()).num_milliseconds() - 10_000;
        let mut cancel = false;
        if ms_away > 0 {
            let ms_delay = Duration::from_millis(ms_away as u64);
            // If, while waiting, ctrl+c is pressed, then just start running the job.
            cancel = cancel_rx.recv_timeout(ms_delay).is_ok();
        }
        loop {
            let ms_away = (start_at - Utc::now().fixed_offset()).num_milliseconds();
            if ms_away > 0 && !cancel {
                eprint!("{}...", f64::round(ms_away as f64 / 1000_f64));
                let ms_delay = Duration::from_millis(min(ms_away as u64, 1000));
                cancel = cancel_rx.recv_timeout(ms_delay).is_ok();
            } else {
                eprintln!();
                break;
            }
        }
    }
    eprintln!("Starting job NOW.");
}

pub fn run_traffic(config: Configuration, urls: Receiver<UrlEntry>) {
    // TODO: A better way to do an end-of-message signal is a completely different channel,
    // or use an enum.
    let stop_logging = Sample {
        completed_at_ms: Utc::now().timestamp_millis(),
        duration_ms: u32::MAX,
        receive_ms: u32::MAX,
        fail: 0,
        status: "__END__".to_string(),
        bytes_up: 12344321,
        bytes_down: 12344321,
        call: "END_RUN".to_string(),
        label: "".to_string(),
        thread: "0".to_string(),
    };
    let terminate_thar = Entry {
        connection: None,
        pageref: None,
        request: Request {
            cookies: vec![],
            headers: vec![],
            method: "".to_string(),
            post_data: None,
            url: "".to_string(),
        },
        response: crate::har::Response {
            content: crate::har::Content {
                compression: None,
                encoding: None,
                mime_type: "".to_string(),
                size: 0,
                text: None,
            },
            cookies: vec![],
            headers: vec![],
            status: -1,
        },
        server_i_p_address: None,
        started_date_time: Utc::now(),
        time: TERMINATE_THAR_TIME,
    };

    let num_threads = if config.threads == 0 {
        std::thread::available_parallelism().map_or(1, |t| t.get())
    } else {
        config.threads
    };
    let run_length = config.time;

    // Add the Connection header according to connection config, if the header isn't already there.
    let mut headers = config.headers.clone();
    if !headers
        .iter()
        .any(|header| header.to_ascii_lowercase().starts_with("connection:"))
    {
        if config.connection.eq_ignore_ascii_case("keep-alive") {
            headers.push("Connection: keep-alive".to_owned());
        } else {
            headers.push("Connection: close".to_owned());
        }
    }

    eprintln!("Using {} threads.", num_threads);

    scope(|scope| {
        let (tx, rx) = bounded(1);
        let (result_tx, result_rx) = bounded(1000);
        let (response_tx, response_rx) = bounded(1000);
        let (stat_liveness_tx, stat_liveness_rx) = bounded(0);
        let (stats_tx, stats_rx) = bounded(1000);
        let (cancel_tx, cancel_rx) = bounded(0);

        let mut builder = Client::builder().user_agent(config.user_agent);
        if !config.timeout.is_zero() {
            builder = builder.timeout(config.timeout);
        } else {
            builder = builder.timeout(None);
        }
        if config.identity_pem.is_some() {
            builder = builder
                .use_rustls_tls()
                .identity(config.identity_pem.unwrap());
        }
        if config.insecure {
            builder = builder
                .danger_accept_invalid_certs(true)
                .danger_accept_invalid_hostnames(true);
        }

        if !config.connection.eq_ignore_ascii_case("keep-alive") {
            builder = builder.pool_max_idle_per_host(0);
        }

        let client = builder.build().unwrap();

        let mut threads = Vec::with_capacity(num_threads);
        let node = config.node;

        // Spin up traffic generators
        for thread in 0..num_threads {
            let thread_rx = rx.clone();
            let thread_client = client.clone();
            let thread_result_tx = result_tx.clone();
            let thread_response_tx = response_tx.clone();
            let thread_baseurl = config.baseurl.clone();
            let thread_base_headers = headers.clone();
            let thread_name = if config.nodes > 1 {
                let thread_id = thread + 1;
                format!("{node}-{thread_id}")
            } else {
                format!("{thread}")
            };
            let handle = scope.spawn(move || {
                traffic_user(
                    thread_baseurl,
                    thread_base_headers,
                    thread_name,
                    thread_rx,
                    thread_client,
                    thread_result_tx,
                    thread_response_tx,
                )
            });
            threads.push(handle);
        }

        // Spin up logger file writer thread
        let logger_thread = scope.spawn(|| logger(&config.results_file, result_rx, stats_tx));

        // Spin up response logger thread
        let response_logger_thread =
            scope.spawn(|| thar_logger(&config.responses_file, response_rx));

        // Listen to manual
        ctrlc::set_handler(move || cancel_tx.send(()).expect("Unable to send cancel signal."))
            .expect("Could not set up Ctrl-C handler.");

        // If job must start at a specifc time, wait until then.
        wait_for_start(config.start_at, &cancel_rx);

        // Spin up cpu and mem stats outputter
        let stats_thread = scope.spawn(|| stats(stat_liveness_rx, stats_rx, config.stat_period));

        // Send traffic
        let start = Instant::now();
        let mut delay_total: Duration = Duration::ZERO;
        let deadline = start + run_length;
        let start_cpu = cputime::cpu();
        let mut cancel = false;
        while start.elapsed() < run_length && !cancel {
            select! {
                recv(urls) -> url_entry => {
                    if url_entry.is_err() {
                        // TODO: start again until time is done.
                        eprintln!("Reached the end of the urls list before the time limit was reached.");
                        break;
                    }
                    let url_entry = url_entry.ok();

                    // I'm sure time will show that this is not ideal: delay is calculated by summing up
                    // the total expected delay thus far, find the difference compared to the elapsed
                    // time, and if greater than 0, sleep.
                    // The expected problem is that if a network hiccup occurs, it *could* cause a ton of
                    // calls to "bunch up" after the hiccup completes, sending a swarm ASAP until delay
                    // catches up again.
                    let call_delay = url_entry.as_ref().unwrap().delay;
                    delay_total += call_delay;
                    let delay = delay_total
                        .checked_sub(start.elapsed())
                        .unwrap_or(Duration::ZERO);
                    if delay > Duration::ZERO {
                        // If a cancel signal is received while waiting, then stop waiting
                        // and start the canceling process.
                        cancel = cancel_rx.recv_timeout(delay).is_ok();
                    }

                    // Send the request (if we're not canceling the operation)
                    if !cancel {
                        tx.send_deadline(url_entry, deadline).unwrap_or_default();
                    }
                },
                recv(cancel_rx) -> _ => {
                    eprintln!("Received request to quit early.");
                    cancel = true;
                },
            }
        }
        eprintln!("Shutting down. Waiting for active requests to finish.");
        debug!("Shutting down threads.");
        // Signal to all traffic generator threads to shutdown
        for _ in 0..num_threads {
            // TODO: Make the shutdown signal in a different channel, because when it is in
            // the same channel, it is possible for the requests to get "backed up".
            tx.send(None).unwrap();
        }

        let end_cpu = cputime::cpu(); // Capture CPU as soon as job completes.

        // Signal to stats thread to shutdown
        drop(stat_liveness_tx);
        if let Err(e) = stats_thread.join() {
            eprintln!(
                "Failed to signal the stats thread to stop gracefully. Error: {:?}",
                e
            );
        }

        // Collect stats
        let total = threads
            .into_iter()
            .map(|t| t.join().unwrap_or(0))
            .sum::<usize>();

        // Signal to logger thread to shutdown
        if let Err(e) = result_tx.send(stop_logging) {
            eprintln!(
                "Failed to signal the logger to stop gracefully. Error: {:?}",
                e
            );
        } else if let Err(e) = logger_thread.join() {
            eprintln!("Failed to join logger thread. Error: {:?}", e);
        }

        // Signal to response logging thread to shutdown
        if let Err(e) = response_tx.send(terminate_thar) {
            eprintln!(
                "Failed to signal the response logger to stop gracefully. Error: {:?}",
                e
            );
        } else if let Err(e) = response_logger_thread.join() {
            eprintln!("Failed to join response logger thread. Error: {:?}", e);
        }

        if log_enabled!(Level::Debug) {
            let diff_cpu = end_cpu - start_cpu;
            debug!(
                "After {}ms, made {} calls. User: {}ms System: {}ms",
                diff_cpu.elapsed.as_millis(),
                total,
                diff_cpu.user.as_millis(),
                end_cpu.system.as_millis()
            );
        }
    });
}
