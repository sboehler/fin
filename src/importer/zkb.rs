//! Importer for Zürcher Kantonalbank (ZKB) account statements.
//!
//! Export the account transactions as CSV from ZKB eBanking. The file is UTF-8
//! encoded with a leading BOM (Latin-1 is decoded as a fallback), semicolon
//! separated, has twelve columns whose amount and balance headers carry the
//! account currency (`Belastung CHF`, `Gutschrift CHF`, `Saldo CHF`), and
//! lists the newest booking first.
//!
//! Batched payments (Sammelbuchungen, e.g. `Belastungen Mobile Banking (2)`)
//! are followed by detail sub-rows whose `Datum` column is empty and which
//! carry the individual counterparty, currency (`Whg`), amount (`Betrag
//! Detail`), and payment purpose (`Zahlungszweck`). When every detail row is
//! in the account currency and their amounts sum to the batch total, the batch
//! is split into one transaction per detail row; otherwise the parent booking
//! is kept with the details attached to its description.

use std::{borrow::Cow, error::Error, io::Write, path::PathBuf, rc::Rc};

use chrono::NaiveDate;
use clap::Args;
use csv::StringRecord;
use rust_decimal::Decimal;

use crate::model::{
    entities::{Assertion, Booking, Transaction},
    printer::Printer,
    registry::Registry,
};

/// The account which receives the counter-postings of all imported
/// transactions. The user is expected to replace it when reconciling
/// the imported journal.
const TBD_ACCOUNT: &str = "Expenses:TBD";

#[derive(Args)]
pub struct Command {
    source: PathBuf,

    /// The ZKB account.
    #[arg(short, long)]
    account: String,
}

impl Command {
    pub fn run(&self, w: &mut impl Write) -> Result<(), Box<dyn Error>> {
        let source = std::fs::read(&self.source)?;
        import(&source, &self.account, w)
    }
}

/// Imports a ZKB CSV account statement and writes the resulting journal to
/// `w`: one transaction per booking (with splittable batch bookings expanded
/// into their detail rows), ordered chronologically, followed by a balance
/// assertion for the final balance if the statement reports one.
///
/// Statements are expected to be UTF-8 (with an optional BOM); Latin-1
/// encoded files are decoded as a fallback.
pub fn import(source: &[u8], account: &str, w: &mut impl Write) -> Result<(), Box<dyn Error>> {
    let registry = Rc::new(Registry::new());
    let account = registry.account_id(account)?;
    let tbd = registry.account_id(TBD_ACCOUNT)?;

    let statement = Statement::parse(&decode(source))?;
    let currency = registry.commodity_id(&statement.currency)?;

    let assertion = statement.final_balance().map(|(date, balance)| Assertion {
        loc: None,
        date,
        account,
        balance,
        commodity: currency,
    });

    let mut bookings = statement.bookings;
    // ZKB exports list the newest booking first; reversing before sorting
    // preserves chronological order within each day as well as across days.
    if is_descending(&bookings) {
        bookings.reverse();
    }
    let mut transactions = bookings
        .into_iter()
        .flat_map(|booking| booking.into_transactions(&statement.currency, account, tbd, currency))
        .collect::<Vec<_>>();
    transactions.sort_by_key(|t| t.date);

    Printer::new(w, registry).journal(&transactions, assertion.as_slice())?;
    Ok(())
}

fn decode(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => Cow::Owned(bytes.iter().map(|&b| b as char).collect()),
    }
}

fn is_descending(bookings: &[BookingRow]) -> bool {
    bookings.windows(2).all(|w| w[0].date >= w[1].date)
}

#[derive(Debug, PartialEq, Eq)]
struct Statement {
    currency: String,
    bookings: Vec<BookingRow>,
}

impl Statement {
    fn parse(source: &str) -> Result<Statement, Box<dyn Error>> {
        let source = source.strip_prefix('\u{feff}').unwrap_or(source);
        let mut records = csv::ReaderBuilder::new()
            .has_headers(false)
            // Report a row with the wrong number of columns as an invalid line
            // rather than letting the reader complain about the header.
            .flexible(true)
            .delimiter(b';')
            .trim(csv::Trim::All)
            .from_reader(source.as_bytes())
            .into_records();
        let currency = match records.next().transpose()? {
            Some(rec) => parse_header(&rec)?,
            None => return Err("unexpected end of file while looking for header".into()),
        };

        let mut bookings: Vec<BookingRow> = Vec::new();
        for record in records {
            let rec = record?;
            if rec.len() != COLUMN_COUNT {
                return Err(format!("invalid line: {rec:?}").into());
            }
            if is_detail_row(&rec) {
                let parent = bookings
                    .last_mut()
                    .ok_or("detail row without a preceding booking")?;
                parent.details.push(DetailRow::parse(&rec, parent.date)?);
            } else {
                bookings.push(BookingRow::parse(&rec)?);
            }
        }
        Ok(Statement { currency, bookings })
    }

    /// Returns the date and balance after the chronologically last booking
    /// which reports a balance. The file order is detected from the dates
    /// rather than assumed, in case it is ever reversed.
    fn final_balance(&self) -> Option<(NaiveDate, Decimal)> {
        let mut with_balance = self
            .bookings
            .iter()
            .filter_map(|b| b.balance.map(|bal| (b.date, bal)));
        if is_descending(&self.bookings) {
            with_balance.next()
        } else {
            with_balance.next_back()
        }
    }
}

/// A parsed booking row, together with any detail sub-rows belonging to it.
#[derive(Debug, PartialEq, Eq)]
struct BookingRow {
    date: NaiveDate,
    description: String,
    /// Positive for credits (`Gutschrift`), negative for debits (`Belastung`).
    quantity: Decimal,
    /// The account balance after this booking, if reported.
    balance: Option<Decimal>,
    /// Sub-rows of a batched booking (Sammelbuchung), in file order.
    details: Vec<DetailRow>,
}

/// A detail sub-row belonging to a batched booking.
#[derive(Debug, PartialEq, Eq)]
struct DetailRow {
    description: String,
    currency: String,
    /// Unsigned amount from `Betrag Detail`; its direction comes from the
    /// parent booking.
    amount: Decimal,
}

/// Columns of a statement row, in file order.
#[derive(Clone, Copy)]
#[allow(dead_code)]
enum Field {
    Date,
    Text,
    DetailCurrency,
    DetailAmount,
    ZkbReference,
    Reference,
    Debit,
    Credit,
    Valuta,
    Balance,
    Purpose,
    Details,
}

const COLUMN_COUNT: usize = 12;

impl Field {
    fn read(self, rec: &StringRecord) -> &str {
        rec.get(self as usize).unwrap_or_default()
    }
}

/// Validates the header and extracts the account currency shared by
/// `Belastung <CCY>`, `Gutschrift <CCY>`, and `Saldo <CCY>`.
fn parse_header(rec: &StringRecord) -> Result<String, Box<dyn Error>> {
    if rec.len() != COLUMN_COUNT
        || Field::Date.read(rec) != "Datum"
        || Field::Text.read(rec) != "Buchungstext"
        || Field::DetailCurrency.read(rec) != "Whg"
        || Field::DetailAmount.read(rec) != "Betrag Detail"
        || Field::ZkbReference.read(rec) != "ZKB-Referenz"
        || Field::Reference.read(rec) != "Referenznummer"
        || Field::Valuta.read(rec) != "Valuta"
        || Field::Purpose.read(rec) != "Zahlungszweck"
        || Field::Details.read(rec) != "Details"
    {
        return Err(format!("invalid header: {rec:?}").into());
    }
    let debit = Field::Debit.read(rec).strip_prefix("Belastung ");
    let credit = Field::Credit.read(rec).strip_prefix("Gutschrift ");
    let balance = Field::Balance.read(rec).strip_prefix("Saldo ");
    match (debit, credit, balance) {
        (Some(c), Some(c2), Some(c3)) if !c.is_empty() && c == c2 && c == c3 => Ok(c.to_string()),
        _ => Err(format!("invalid header: {rec:?}").into()),
    }
}

/// A detail sub-row carries no date, account-currency amount, or running
/// balance of its own.
fn is_detail_row(rec: &StringRecord) -> bool {
    Field::Date.read(rec).is_empty()
        && Field::Debit.read(rec).is_empty()
        && Field::Credit.read(rec).is_empty()
        && Field::Balance.read(rec).is_empty()
}

impl BookingRow {
    fn parse(rec: &StringRecord) -> Result<BookingRow, Box<dyn Error>> {
        let date = Field::Date.read(rec);
        let date = NaiveDate::parse_from_str(date, "%d.%m.%Y")
            .map_err(|e| format!("invalid date {date:?}: {e}"))?;
        let quantity = parse_quantity(Field::Credit.read(rec), Field::Debit.read(rec))
            .map_err(|e| format!("{e} on {date}"))?;
        let balance = match Field::Balance.read(rec) {
            "" => None,
            s => Some(
                parse_decimal(s).map_err(|e| format!("invalid balance {s:?} on {date}: {e}"))?,
            ),
        };
        let foreign = format_foreign(
            Field::DetailAmount.read(rec),
            Field::DetailCurrency.read(rec),
        );
        let description = describe(
            Field::Text.read(rec),
            Field::Details.read(rec),
            Field::Purpose.read(rec),
            &foreign,
        );
        Ok(BookingRow {
            date,
            description,
            quantity,
            balance,
            details: Vec::new(),
        })
    }

    fn into_transactions(
        self,
        statement_currency: &str,
        account: crate::model::entities::AccountID,
        tbd: crate::model::entities::AccountID,
        currency: crate::model::entities::CommodityID,
    ) -> Vec<Transaction> {
        let splittable = !self.details.is_empty()
            && self
                .details
                .iter()
                .all(|d| d.currency == statement_currency)
            && self.details.iter().map(|d| d.amount).sum::<Decimal>() == self.quantity.abs();

        if splittable {
            let debit = self.quantity.is_sign_negative();
            return self
                .details
                .into_iter()
                .map(|detail| {
                    let quantity = if debit { -detail.amount } else { detail.amount };
                    let description = if detail.description.is_empty() {
                        self.description.clone()
                    } else {
                        detail.description
                    };
                    Transaction {
                        loc: None,
                        date: self.date,
                        description: Rc::new(description),
                        bookings: Booking::create(tbd, account, quantity, currency, None),
                        targets: None,
                    }
                })
                .collect();
        }

        let mut description = self.description;
        for detail in self.details {
            let amount = format_foreign(&detail.amount.to_string(), &detail.currency);
            let line = join(&[&detail.description, &amount]);
            if !line.is_empty() {
                if !description.is_empty() {
                    description.push('\n');
                }
                description.push_str(&line);
            }
        }
        vec![Transaction {
            loc: None,
            date: self.date,
            description: Rc::new(description),
            bookings: Booking::create(tbd, account, self.quantity, currency, None),
            targets: None,
        }]
    }
}

impl DetailRow {
    fn parse(rec: &StringRecord, date: NaiveDate) -> Result<DetailRow, Box<dyn Error>> {
        let amount_str = Field::DetailAmount.read(rec);
        let amount = parse_decimal(amount_str)
            .map_err(|e| format!("invalid detail amount {amount_str:?} on {date}: {e}"))?;
        let description = describe(
            Field::Text.read(rec),
            Field::Details.read(rec),
            Field::Purpose.read(rec),
            "",
        );
        Ok(DetailRow {
            description,
            currency: Field::DetailCurrency.read(rec).to_string(),
            amount,
        })
    }
}

/// Exactly one of the credit / debit fields must be set. Both are positive in
/// ZKB exports, so debits are negated.
fn parse_quantity(credit: &str, debit: &str) -> Result<Decimal, Box<dyn Error>> {
    match (credit, debit) {
        (c, "") if !c.is_empty() => Ok(parse_decimal(c)?),
        ("", d) if !d.is_empty() => Ok(-parse_decimal(d)?),
        _ => Err(format!("invalid amount fields {credit:?} {debit:?}").into()),
    }
}

/// Parses an amount with optional thousands separators, e.g. `1'234.50`.
fn parse_decimal(s: &str) -> Result<Decimal, rust_decimal::Error> {
    s.replace('\'', "").parse()
}

/// Formats an auxiliary amount and currency pair, e.g. `52.30 EUR`.
fn format_foreign(amount: &str, currency: &str) -> String {
    match (amount, currency) {
        ("", _) | (_, "") => String::new(),
        (amount, currency) => format!("{amount} {currency}"),
    }
}

/// Builds a transaction description from `Buchungstext`, `Details`,
/// `Zahlungszweck`, and an optional auxiliary amount.
///
/// ZKB often truncates the counterparty in `Buchungstext` (`<kind>: <prefix>`)
/// and puts the full counterparty in `Details`. When `Details` extends or
/// duplicates that suffix, the two are merged instead of repeating it.
fn describe(text: &str, details: &str, purpose: &str, foreign: &str) -> String {
    let main = merge_text_and_details(text, details);
    join(&[&main, purpose, foreign])
}

fn merge_text_and_details<'a>(text: &'a str, details: &'a str) -> Cow<'a, str> {
    if details.is_empty() {
        return Cow::Borrowed(text);
    }
    if text.is_empty() || details.starts_with(text) {
        return Cow::Borrowed(details);
    }
    if let Some((prefix, rest)) = text.split_once(": ")
        && !rest.is_empty()
        && details.starts_with(rest)
    {
        return Cow::Owned(format!("{prefix}: {details}"));
    }
    Cow::Owned(join(&[text, details]))
}

fn join(parts: &[&str]) -> String {
    parts
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" / ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    const HEADER: &str = "\"Datum\";\"Buchungstext\";\"Whg\";\"Betrag Detail\";\"ZKB-Referenz\";\"Referenznummer\";\"Belastung CHF\";\"Gutschrift CHF\";\"Valuta\";\"Saldo CHF\";\"Zahlungszweck\";\"Details\"\n";

    fn date(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, day).unwrap()
    }

    fn dec(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    fn import_to_string(source: &[u8]) -> String {
        let mut out = Vec::new();
        import(source, "Assets:ZKB:Checking", &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn test_parse_statement() {
        let source = format!(
            "\u{feff}{HEADER}\
             \"26.11.2026\";\"Belastung Mobile Banking: Muster Arzt AG, Hauptstrasse 1, 8000\";\"\";\"\";\"Z1\";\"\";\"375.00\";\"\";\"26.11.2026\";\"1'625.00\";\"\";\"Muster Arzt AG, Hauptstrasse 1, 8000 Zürich, CH\"\n\
             \"25.11.2026\";\"Gutschrift Salär: ACME AG, Bahnhofstrasse 10\";\"\";\"\";\"Z2\";\"\";\"\";\"2'000.00\";\"25.11.2026\";\"2'000.00\";\"Lohn November\";\"ACME AG, Bahnhofstrasse 10, 8001 Zürich\"\n"
        );
        let statement = Statement::parse(&source).unwrap();
        assert_eq!(statement.currency, "CHF");
        assert_eq!(
            statement.bookings,
            vec![
                BookingRow {
                    date: date(26),
                    description:
                        "Belastung Mobile Banking: Muster Arzt AG, Hauptstrasse 1, 8000 Zürich, CH"
                            .into(),
                    quantity: dec("-375.00"),
                    balance: Some(dec("1625.00")),
                    details: vec![],
                },
                BookingRow {
                    date: date(25),
                    description:
                        "Gutschrift Salär: ACME AG, Bahnhofstrasse 10, 8001 Zürich / Lohn November"
                            .into(),
                    quantity: dec("2000.00"),
                    balance: Some(dec("2000.00")),
                    details: vec![],
                },
            ]
        );
        assert_eq!(statement.final_balance(), Some((date(26), dec("1625.00"))));
    }

    /// The currency in the header determines the statement currency.
    #[test]
    fn test_parse_non_chf_currency() {
        let source = "\"Datum\";\"Buchungstext\";\"Whg\";\"Betrag Detail\";\"ZKB-Referenz\";\"Referenznummer\";\"Belastung EUR\";\"Gutschrift EUR\";\"Valuta\";\"Saldo EUR\";\"Zahlungszweck\";\"Details\"\n\
                      \"10.11.2026\";\"Gutschrift\";\"\";\"\";\"Z1\";\"\";\"\";\"50.00\";\"10.11.2026\";\"50.00\";\"\";\"\"\n";
        assert_eq!(
            import_to_string(source.as_bytes()),
            "2026-11-10\n\
             \x20 Gutschrift\n\
             Assets:ZKB:Checking\n\
             <- Expenses:TBD             50.00 EUR\n\
             \n\
             2026-11-10 balance\n\
             Assets:ZKB:Checking         50.00 EUR\n"
        );
    }

    #[test]
    fn test_describe_merges_text_and_details() {
        // Truncated suffix in Buchungstext is replaced with full Details.
        assert_eq!(
            describe(
                "Belastung eBill: Firma AG, Strasse 1",
                "Firma AG, Strasse 1, 8000 Zürich",
                "Rechnung 42",
                ""
            ),
            "Belastung eBill: Firma AG, Strasse 1, 8000 Zürich / Rechnung 42"
        );
        // Exact match is not repeated.
        assert_eq!(
            describe(
                "Belastung eBill: Firma AG, 8000 Zürich",
                "Firma AG, 8000 Zürich",
                "",
                ""
            ),
            "Belastung eBill: Firma AG, 8000 Zürich"
        );
        // Unrelated details are appended.
        assert_eq!(
            describe("Kartenbezahlung", "Kurs 0.95", "", "52.30 EUR"),
            "Kartenbezahlung / Kurs 0.95 / 52.30 EUR"
        );
    }

    /// A batch booking whose detail rows are in the account currency and sum
    /// to the batch total is expanded into one transaction per detail row.
    #[test]
    fn test_import_splits_batch_booking() {
        let source = format!(
            "{HEADER}\
             \"18.11.2026\";\"Belastungen Mobile Banking (2)\";\"\";\"\";\"Z1\";\"\";\"275.85\";\"\";\"18.11.2026\";\"724.15\";\"\";\"\"\n\
             \"\";\"Bahn AG, Bern, CH\";\"CHF\";\"255.00\";\"\";\"\";\"\";\"\";\"\";\"\";\"\";\"\"\n\
             \"\";\"Shop AG, Basel, CH\";\"CHF\";\"20.85\";\"\";\"\";\"\";\"\";\"\";\"\";\"Rechnung 123\";\"\"\n"
        );
        assert_eq!(
            import_to_string(source.as_bytes()),
            "2026-11-18\n\
             \x20 Bahn AG, Bern, CH\n\
             Assets:ZKB:Checking\n\
             -> Expenses:TBD            255.00 CHF\n\
             \n\
             2026-11-18\n\
             \x20 Shop AG, Basel, CH / Rechnung 123\n\
             Assets:ZKB:Checking\n\
             -> Expenses:TBD             20.85 CHF\n\
             \n\
             2026-11-18 balance\n\
             Assets:ZKB:Checking        724.15 CHF\n"
        );
    }

    /// A batch credit gives positive quantities to its split transactions.
    #[test]
    fn test_import_splits_batch_credit() {
        let source = format!(
            "{HEADER}\
             \"18.11.2026\";\"Gutschriften (2)\";\"\";\"\";\"Z1\";\"\";\"\";\"150.00\";\"18.11.2026\";\"150.00\";\"\";\"\"\n\
             \"\";\"Kunde A\";\"CHF\";\"100.00\";\"\";\"\";\"\";\"\";\"\";\"\";\"\";\"\"\n\
             \"\";\"Kunde B\";\"CHF\";\"50.00\";\"\";\"\";\"\";\"\";\"\";\"\";\"\";\"\"\n"
        );
        assert_eq!(
            import_to_string(source.as_bytes()),
            "2026-11-18\n\
             \x20 Kunde A\n\
             Assets:ZKB:Checking\n\
             <- Expenses:TBD            100.00 CHF\n\
             \n\
             2026-11-18\n\
             \x20 Kunde B\n\
             Assets:ZKB:Checking\n\
             <- Expenses:TBD             50.00 CHF\n\
             \n\
             2026-11-18 balance\n\
             Assets:ZKB:Checking        150.00 CHF\n"
        );
    }

    /// A batch booking whose detail rows cannot be matched to the account
    /// currency total (e.g. foreign currency details) is kept as a single
    /// transaction with the details listed in its description.
    #[test]
    fn test_import_keeps_unsplittable_batch() {
        let source = format!(
            "{HEADER}\
             \"18.11.2026\";\"Belastungen Ausland (2)\";\"\";\"\";\"Z1\";\"\";\"100.00\";\"\";\"18.11.2026\";\"900.00\";\"\";\"\"\n\
             \"\";\"Vendor A\";\"EUR\";\"60.00\";\"\";\"\";\"\";\"\";\"\";\"\";\"\";\"\"\n\
             \"\";\"Vendor B\";\"EUR\";\"45.00\";\"\";\"\";\"\";\"\";\"\";\"\";\"Inv 2\";\"\"\n"
        );
        assert_eq!(
            import_to_string(source.as_bytes()),
            "2026-11-18\n\
             \x20 Belastungen Ausland (2)\n\
             \x20 Vendor A / 60.00 EUR\n\
             \x20 Vendor B / Inv 2 / 45.00 EUR\n\
             Assets:ZKB:Checking\n\
             -> Expenses:TBD            100.00 CHF\n\
             \n\
             2026-11-18 balance\n\
             Assets:ZKB:Checking        900.00 CHF\n"
        );
    }

    /// Bookings exported newest-first are reversed into chronological order,
    /// including within the same day.
    #[test]
    fn test_import_reverses_descending_order() {
        let source = format!(
            "{HEADER}\
             \"05.11.2026\";\"Second\";\"\";\"\";\"Z2\";\"\";\"40.00\";\"\";\"05.11.2026\";\"60.00\";\"\";\"\"\n\
             \"05.11.2026\";\"First\";\"\";\"\";\"Z1\";\"\";\"\";\"100.00\";\"05.11.2026\";\"100.00\";\"\";\"\"\n"
        );
        assert_eq!(
            import_to_string(source.as_bytes()),
            "2026-11-05\n\
             \x20 First\n\
             Assets:ZKB:Checking\n\
             <- Expenses:TBD            100.00 CHF\n\
             \n\
             2026-11-05\n\
             \x20 Second\n\
             Assets:ZKB:Checking\n\
             -> Expenses:TBD             40.00 CHF\n\
             \n\
             2026-11-05 balance\n\
             Assets:ZKB:Checking         60.00 CHF\n"
        );
    }

    #[test]
    fn test_final_balance() {
        let booking = |day: u32, balance: Option<&str>| BookingRow {
            date: date(day),
            description: String::new(),
            quantity: Decimal::ZERO,
            balance: balance.map(dec),
            details: vec![],
        };
        let stmt = |bookings| Statement {
            currency: "CHF".into(),
            bookings,
        };
        assert_eq!(stmt(vec![]).final_balance(), None);
        assert_eq!(stmt(vec![booking(1, None)]).final_balance(), None);
        // most recent first
        assert_eq!(
            stmt(vec![
                booking(3, Some("30")),
                booking(3, Some("20")),
                booking(1, Some("10")),
            ])
            .final_balance(),
            Some((date(3), dec("30")))
        );
        // oldest first
        assert_eq!(
            stmt(vec![
                booking(1, Some("10")),
                booking(3, Some("20")),
                booking(3, Some("30")),
            ])
            .final_balance(),
            Some((date(3), dec("30")))
        );
        // skips rows without balance
        assert_eq!(
            stmt(vec![booking(3, None), booking(1, Some("10"))]).final_balance(),
            Some((date(1), dec("10")))
        );
    }

    #[test]
    fn test_parse_errors() {
        let err = |source: &str| Statement::parse(source).unwrap_err().to_string();
        assert!(err("").starts_with("unexpected end of file"));
        assert!(err("a;b;c\n").starts_with("invalid header"));
        // Mismatched currencies in header.
        assert!(
            err("Datum;Buchungstext;Whg;Betrag Detail;ZKB-Referenz;Referenznummer;Belastung CHF;Gutschrift EUR;Valuta;Saldo CHF;Zahlungszweck;Details\n")
                .starts_with("invalid header")
        );
        assert!(err(&format!("{HEADER}a;b;c\n")).starts_with("invalid line"));
        assert!(
            err(&format!("{HEADER};\"Detail\";CHF;10.00;;;;;;;;\n"))
                .starts_with("detail row without a preceding booking")
        );
        assert!(
            err(&format!(
                "{HEADER}\"2026-11-05\";\"X\";\"\";\"\";\"\";\"\";\"10.00\";\"\";\"\";\"\";\"\";\"\"\n"
            ))
            .starts_with("invalid date")
        );
        assert!(
            err(&format!(
                "{HEADER}\"05.11.2026\";\"X\";\"\";\"\";\"\";\"\";\"10.00\";\"5.00\";\"\";\"\";\"\";\"\"\n"
            ))
            .starts_with("invalid amount fields")
        );
        assert!(
            err(&format!(
                "{HEADER}\"05.11.2026\";\"X\";\"\";\"\";\"\";\"\";\"\";\"\";\"\";\"\";\"\";\"\"\n"
            ))
            .starts_with("invalid amount fields")
        );
        assert!(
            err(&format!(
                "{HEADER}\"05.11.2026\";\"X\";\"\";\"\";\"\";\"\";\"10.00\";\"\";\"\";\"abc\";\"\";\"\"\n"
            ))
            .starts_with("invalid balance")
        );
        assert!(
            err(&format!(
                "{HEADER}\"05.11.2026\";\"Batch\";\"\";\"\";\"\";\"\";\"10.00\";\"\";\"\";\"\";\"\";\"\"\n\
                 \"\";\"Detail\";\"CHF\";\"abc\";\"\";\"\";\"\";\"\";\"\";\"\";\"\";\"\"\n"
            ))
            .starts_with("invalid detail amount")
        );
    }

    #[test]
    fn test_decode_latin1() {
        assert_eq!(decode(b"Sal\xe4r"), "Salär");
        assert_eq!(decode("Salär".as_bytes()), "Salär");
    }
}
