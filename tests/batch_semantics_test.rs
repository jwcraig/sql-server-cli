//! DB-backed checks that `sql` and `admin sql` run `GO` scripts like `sqlcmd -b`:
//! one session, session state carried across batches, stop at the first error.
//! Opt-in: set `SSCLI_INTEGRATION_TESTS=1` plus connection settings. The
//! rollback test creates and rolls back a table in the target database.

mod common;

use assert_cmd::cargo::cargo_bin_cmd;
use predicates::prelude::PredicateBooleanExt;

/// A transaction, `#temp` table, `SET` option and `USE` from earlier batches are
/// all still in effect in the last batch, which then commits.
const SPANNING_SCRIPT: &str = "\
USE tempdb;
SET XACT_ABORT ON;
BEGIN TRANSACTION;
GO
CREATE TABLE #carried (id int);
INSERT #carried VALUES (1);
GO
SELECT @@TRANCOUNT AS trancount,
       (SELECT COUNT(*) FROM #carried) AS temp_rows,
       CASE WHEN (@@OPTIONS & 16384) = 16384 THEN 1 ELSE 0 END AS xact_abort,
       DB_NAME() AS db;
COMMIT TRANSACTION;
GO
";

fn spanning_row(stdout: &[u8]) -> serde_json::Value {
    let value: serde_json::Value = serde_json::from_slice(stdout).expect("json");
    value["resultSets"][0]["rows"][0].clone()
}

#[test]
fn sql_carries_transaction_and_session_state_across_batches() {
    if !common::integration_enabled() {
        return;
    }

    let output = cargo_bin_cmd!("sscli")
        .args(["sql", "--json", "--stdin"])
        .write_stdin(SPANNING_SCRIPT)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    assert_eq!(
        spanning_row(&output),
        serde_json::json!([1, 1, 1, "tempdb"])
    );
}

#[test]
fn admin_sql_carries_transaction_and_session_state_across_batches() {
    if !common::integration_enabled() {
        return;
    }

    let output = cargo_bin_cmd!("sscli")
        .args(["admin", "sql", "--json", SPANNING_SCRIPT])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    assert_eq!(
        spanning_row(&output),
        serde_json::json!([1, 1, 1, "tempdb"])
    );
}

#[test]
fn sql_stops_at_first_failing_batch_and_rolls_back_open_transaction() {
    if !common::integration_enabled() {
        return;
    }
    let table = format!("dbo.sscli_rollback_probe_{}", std::process::id());
    let script = format!(
        "BEGIN TRANSACTION;\nGO\nCREATE TABLE {table} (id int);\nGO\n\
         SELECT 1/0 AS boom;\nGO\nTHROW 50001, 'batch after the failure ran', 1;\nGO\n\
         COMMIT TRANSACTION;\nGO\n"
    );

    let failed = cargo_bin_cmd!("sscli")
        .args(["sql", "--stdin"])
        .write_stdin(script)
        .assert()
        .failure()
        .get_output()
        .stderr
        .clone();
    let stderr = String::from_utf8_lossy(&failed);
    assert!(stderr.contains("Divide by zero"), "{stderr}");
    assert!(!stderr.contains("batch after the failure ran"), "{stderr}");

    // The script never committed, so closing its session rolled the table back.
    let check = common::run_json([
        "sql",
        "--json",
        &format!("SELECT OBJECT_ID(N'{table}') AS probe"),
    ]);
    assert_eq!(
        check["resultSets"][0]["rows"][0][0],
        serde_json::Value::Null
    );
}

#[test]
fn sql_sends_batch_text_verbatim_like_sqlcmd() {
    if !common::integration_enabled() {
        return;
    }
    // The server stores a module's batch text as its definition, so trailing
    // blank lines and whitespace must survive the GO split.
    let body = "\r\nCREATE PROCEDURE #sscli_def_probe\r\nAS\r\n\tSELECT 1;  \r\n\r\n";
    let script = format!(
        "\u{feff}{body}GO\r\nSELECT m.definition FROM tempdb.sys.sql_modules m \
         WHERE m.object_id = OBJECT_ID(N'tempdb..#sscli_def_probe');\r\n"
    );

    let output = cargo_bin_cmd!("sscli")
        .args(["sql", "--json", "--stdin"])
        .write_stdin(script)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let value: serde_json::Value = serde_json::from_slice(&output).expect("json");
    assert_eq!(value["resultSets"][0]["rows"][0][0], body);
}

#[test]
fn sql_query_timeout_cancels_before_first_row() {
    if !common::integration_enabled() {
        return;
    }

    cargo_bin_cmd!("sscli")
        .args([
            "--query-timeout",
            "1",
            "sql",
            "WAITFOR DELAY '00:00:15'; SELECT 1;",
        ])
        .timeout(std::time::Duration::from_secs(10))
        .assert()
        .failure()
        .stderr(predicates::str::contains("Query timed out after 1s"))
        .stderr(predicates::str::contains("--query-timeout <SECONDS>"))
        .stderr(
            predicates::str::contains("Cancellation sent to SQL Server").or(
                predicates::str::contains("SQL Server acknowledged cancellation"),
            ),
        );
}

#[test]
fn sql_decode_error_cancels_the_batch_and_stops_the_script() {
    if !common::integration_enabled() {
        return;
    }

    // The binary conversion returns a lone UTF-16 surrogate. NOWAIT flushes
    // the row while the request is still in WAITFOR.
    cargo_bin_cmd!("sscli")
        .args([
            "sql",
            "--continue-on-error",
            "SELECT CONVERT(nvarchar(1), 0x00D8);\n\
             RAISERROR('flush row', 10, 1) WITH NOWAIT;\n\
             WAITFOR DELAY '00:00:15';\nGO\n\
             THROW 50001, 'batch after decoding failed ran', 1;",
        ])
        .timeout(std::time::Duration::from_secs(10))
        .assert()
        .failure()
        .stderr(predicates::str::contains("UTF-16"))
        .stderr(
            predicates::str::contains("Cancellation sent to SQL Server").or(
                predicates::str::contains("SQL Server acknowledged cancellation"),
            ),
        )
        .stderr(predicates::str::contains("batch after decoding failed ran").not());
}

#[test]
fn sql_query_timeout_covers_results_and_stops_the_script() {
    if !common::integration_enabled() {
        return;
    }

    let script = "\
SELECT 1;
GO
SELECT @value AS first_row;
RAISERROR('flush first row', 10, 1) WITH NOWAIT;
WAITFOR DELAY '00:00:15';
SELECT 2 AS late_row;
GO
THROW 50001, 'batch after cancellation ran', 1;
GO
";

    cargo_bin_cmd!("sscli")
        .args([
            "sql",
            "--stdin",
            "--continue-on-error",
            "--query-timeout",
            "1",
            "--param",
            "value=ready",
        ])
        .write_stdin(script)
        .timeout(std::time::Duration::from_secs(10))
        .assert()
        .failure()
        .stderr(predicates::str::contains("Batch 2 of 3 failed"))
        .stderr(predicates::str::contains("Query timed out after 1s"))
        .stderr(predicates::str::contains("batch after cancellation ran").not());
}

#[test]
fn sql_query_timeout_starts_over_for_each_go_batch() {
    if !common::integration_enabled() {
        return;
    }

    let output = common::run_json([
        "sql",
        "--query-timeout",
        "1",
        "--json",
        "WAITFOR DELAY '00:00:00.650'; SELECT 1;\nGO\nWAITFOR DELAY '00:00:00.650'; SELECT 2;",
    ]);
    assert_eq!(output["resultSets"][0]["rows"][0][0], 1);
    assert_eq!(output["resultSets"][1]["rows"][0][0], 2);
}
