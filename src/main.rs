use clap::Parser;
use csv::{ReaderBuilder, StringRecord, WriterBuilder};
use rusqlite::{
    Connection, params_from_iter,
    types::{Value, ValueRef},
};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Parser, Debug)]
struct Args {
    /// One or more CSV files to load as tables.
    ///
    /// The table name is derived from the file name by default,
    /// or you can specify it explicitly with `table_name=path/to/file.csv`.
    #[clap(required = true)]
    tables: Vec<TableSpec>,

    /// SQL query to run against the loaded tables
    query: String,
}

#[derive(Debug, Clone)]
struct TableSpec {
    table_name: String,
    csv_path: PathBuf,
}

impl FromStr for TableSpec {
    type Err = String;

    fn from_str(item: &str) -> Result<Self, Self::Err> {
        let (table_name, csv_path) = if let Some(x) = item.split_once('=') {
            x
        } else {
            let table_name = Path::new(item)
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(|| format!("Invalid CSV path: {item}"))?;
            (table_name, item)
        };

        if table_name.trim().is_empty() {
            return Err(format!("Empty table name in table spec '{item}'"));
        }

        Ok(Self {
            table_name: sanitize_identifier(table_name),
            csv_path: PathBuf::from(csv_path),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SqlType {
    Integer,
    Real,
    Text,
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = Args::parse();

    let conn = Connection::open_in_memory()?;

    for spec in &args.tables {
        load_csv_into_sqlite(&conn, spec)?;
    }

    run_query_and_write_csv(&conn, &args.query)?;

    Ok(())
}

fn load_csv_into_sqlite(conn: &Connection, spec: &TableSpec) -> Result<(), Box<dyn Error>> {
    let mut rdr = ReaderBuilder::new()
        .has_headers(true)
        .from_path(&spec.csv_path)?;

    let headers: Vec<String> = rdr.headers()?.iter().map(sanitize_identifier).collect();

    let rows: Vec<StringRecord> = rdr.records().collect::<Result<_, _>>()?;

    let column_types = infer_column_types(&rows, headers.len());

    create_table(conn, &spec.table_name, &headers, &column_types)?;
    insert_rows(conn, &spec.table_name, &headers, &column_types, &rows)?;
    Ok(())
}

fn infer_column_types(rows: &[StringRecord], width: usize) -> Vec<SqlType> {
    let mut types = vec![SqlType::Integer; width];

    for row in rows {
        for (i, field) in row.iter().enumerate().take(width) {
            let field = field.trim();
            if field.is_empty() {
                continue;
            }

            types[i] = types[i].max(infer_field_type(field));
        }
    }

    types
}

fn infer_field_type(field: &str) -> SqlType {
    if field.parse::<i64>().is_ok() {
        SqlType::Integer
    } else if field.parse::<f64>().is_ok() {
        SqlType::Real
    } else {
        SqlType::Text
    }
}

fn create_table(
    conn: &Connection,
    table_name: &str,
    headers: &[String],
    types: &[SqlType],
) -> Result<(), Box<dyn Error>> {
    let cols = headers
        .iter()
        .zip(types.iter())
        .map(|(name, ty)| format!("\"{}\" {}", name, sql_type_name(*ty)))
        .collect::<Vec<_>>()
        .join(", ");

    let sql = format!("CREATE TABLE \"{}\" ({})", table_name, cols);
    conn.execute(&sql, [])?;
    Ok(())
}

fn insert_rows(
    conn: &Connection,
    table_name: &str,
    headers: &[String],
    types: &[SqlType],
    rows: &[StringRecord],
) -> Result<(), Box<dyn Error>> {
    if rows.is_empty() {
        return Ok(());
    }

    let quoted_cols = headers
        .iter()
        .map(|h| format!("\"{}\"", h))
        .collect::<Vec<_>>()
        .join(", ");

    let placeholders = (0..headers.len())
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(", ");

    let sql = format!(
        "INSERT INTO \"{}\" ({}) VALUES ({})",
        table_name, quoted_cols, placeholders
    );

    conn.execute("BEGIN TRANSACTION", [])?;

    {
        let mut stmt = conn.prepare(&sql)?;

        for row in rows {
            let values = row
                .iter()
                .enumerate()
                .map(|(i, field)| parse_sqlite_value(field, types[i]))
                .collect::<Vec<Value>>();

            stmt.execute(params_from_iter(values))?;
        }
    }

    conn.execute("COMMIT", [])?;
    Ok(())
}

fn parse_sqlite_value(field: &str, ty: SqlType) -> Value {
    let trimmed = field.trim();

    if trimmed.is_empty() {
        return Value::Null;
    }

    match ty {
        SqlType::Integer => match trimmed.parse::<i64>() {
            Ok(v) => Value::Integer(v),
            Err(_) => Value::Text(trimmed.to_string()),
        },
        SqlType::Real => match trimmed.parse::<f64>() {
            Ok(v) => Value::Real(v),
            Err(_) => Value::Text(trimmed.to_string()),
        },
        SqlType::Text => Value::Text(trimmed.to_string()),
    }
}

fn sql_type_name(ty: SqlType) -> &'static str {
    match ty {
        SqlType::Integer => "INTEGER",
        SqlType::Real => "REAL",
        SqlType::Text => "TEXT",
    }
}

fn run_query_and_write_csv(conn: &Connection, query: &str) -> Result<(), Box<dyn Error>> {
    let mut stmt = conn.prepare(query)?;
    let column_names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();

    let mut wtr = WriterBuilder::new().from_writer(std::io::stdout());
    wtr.write_record(&column_names)?;

    let col_count = stmt.column_count();
    let mut rows = stmt.query([])?;

    while let Some(row) = rows.next()? {
        let record = (0..col_count)
            .map(|i| sqlite_value_ref_to_string(row.get_ref(i).unwrap()))
            .collect::<Vec<String>>();

        wtr.write_record(&record)?;
    }

    wtr.flush()?;
    Ok(())
}

fn sqlite_value_ref_to_string(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => String::new(),
        ValueRef::Integer(v) => v.to_string(),
        ValueRef::Real(v) => v.to_string(),
        ValueRef::Text(v) => String::from_utf8_lossy(v).into_owned(),
        ValueRef::Blob(v) => {
            let mut s = String::with_capacity(v.len() * 2);
            for b in v {
                use std::fmt::Write;
                let _ = write!(s, "{:02x}", b);
            }
            s
        }
    }
}

fn sanitize_identifier(input: &str) -> String {
    let mut out = String::with_capacity(input.len());

    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }

    out.trim_matches('_').to_string()
}
