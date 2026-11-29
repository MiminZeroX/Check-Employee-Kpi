//! e-Tax Invoice & e-Receipt export: XML following the ETDA standard ขมธอ. 3-2560
//! (guideline ER3-2560, UN/CEFACT Cross Industry Invoice based).
//!
//! Document types: T02 ใบแจ้งหนี้/ใบกำกับภาษี, T01 ใบรับ (ใบเสร็จรับเงิน),
//! 80 ใบเพิ่มหนี้, 81 ใบลดหนี้.
//!
//! The XML is unsigned. Sending to the Revenue Department needs it signed (XAdES) with the
//! company's certificate, either by an e-Tax service provider or by "e-Tax Invoice by Email"
//! (ETDA time-stamping). Validate the files with the provider / RD validation tool before going live.

use axum::{
    extract::{Path, Query, State},
    http::header,
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use chrono::{NaiveDate, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Deserialize;
use serde_json::json;

use crate::{
    auth::{audit, AuthUser},
    erp::r2,
    error::{bad, AppError, AppResult},
    routes::{
        accounting::company,
        sales::{lines, load, totals, DocRow, LineReq},
    },
    state::AppState,
    util::{local_today, setting},
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/sales/docs/{id}/etax.xml", get(one))
        .route("/sales/etax.zip", get(month_zip))
}

fn x(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => o.push(c),
        }
    }
    o
}

fn amt(tag: &str, v: Decimal) -> String {
    format!("<ram:{tag} currencyID=\"THB\">{:.2}</ram:{tag}>", r2(v))
}

/// "สาขาที่ 00012" / "สาขา 00012" -> "00012"; head office or unknown -> "00000".
pub fn branch_code(text: Option<&str>) -> String {
    let digits: String = text.unwrap_or("").chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() == 5 { digits } else { "00000".into() }
}

fn postcode(addr: &str) -> Option<String> {
    let chars: Vec<char> = addr.chars().collect();
    let mut best = None;
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            if i - start == 5 {
                best = Some(chars[start..i].iter().collect());
            }
        } else {
            i += 1;
        }
    }
    best
}

struct Party<'a> {
    name: &'a str,
    tax_id: Option<&'a str>,
    branch: String,
    address: &'a str,
    email: Option<String>,
}

fn party(tag: &str, p: &Party) -> String {
    let tax = match p.tax_id.filter(|t| t.len() == 13) {
        Some(t) => format!("<ram:SpecifiedTaxRegistration><ram:ID schemeID=\"TXID\">{}{}</ram:ID></ram:SpecifiedTaxRegistration>", x(t), p.branch),
        // buyer without a tax ID (e.g. a private person)
        None => "<ram:SpecifiedTaxRegistration><ram:ID schemeID=\"OTHR\">N/A</ram:ID></ram:SpecifiedTaxRegistration>".into(),
    };
    let contact = p
        .email
        .as_deref()
        .filter(|e| e.contains('@'))
        .map(|e| format!("<ram:DefinedTradeContact><ram:EmailURIUniversalCommunication><ram:URIID>{}</ram:URIID></ram:EmailURIUniversalCommunication></ram:DefinedTradeContact>", x(e)))
        .unwrap_or_default();
    let pc = postcode(p.address).map(|c| format!("<ram:PostcodeCode>{c}</ram:PostcodeCode>")).unwrap_or_default();
    format!(
        "<ram:{tag}><ram:Name>{}</ram:Name>{tax}{contact}<ram:PostalTradeAddress>{pc}<ram:LineOne>{}</ram:LineOne><ram:CountryID schemeID=\"3166-1 alpha-2\">TH</ram:CountryID></ram:PostalTradeAddress></ram:{tag}>",
        x(p.name),
        x(if p.address.trim().is_empty() { "-" } else { p.address.trim() }),
    )
}

fn date_time(d: NaiveDate) -> String {
    format!("{}T00:00:00", d.format("%Y-%m-%d"))
}

/// (type code, name, root element)
fn kind(d: &DocRow) -> AppResult<(&'static str, &'static str, &'static str)> {
    Ok(match d.doc_type.as_str() {
        "invoice" => ("T02", "ใบแจ้งหนี้/ใบกำกับภาษี", "TaxInvoice"),
        "receipt" => ("T01", "ใบรับ (ใบเสร็จรับเงิน)", "Receipt"),
        "debit_note" => ("80", "ใบเพิ่มหนี้", "DebitCreditNote"),
        "credit_note" => ("81", "ใบลดหนี้", "DebitCreditNote"),
        _ => return Err(bad("เอกสารชนิดนี้ไม่ใช่เอกสาร e-Tax (ใบเสนอราคาไม่ต้องส่ง)")),
    })
}

pub async fn build_xml(st: &AppState, d: &DocRow) -> AppResult<String> {
    let (code, name, root) = kind(d)?;
    if d.doc_no.is_none() || d.status == "draft" {
        return Err(bad("เอกสารยังไม่ได้ออก"));
    }
    if d.doc_type != "receipt" && d.vat_mode == "none" {
        return Err(bad("เอกสารที่ไม่มีภาษีมูลค่าเพิ่มไม่ใช่ใบกำกับภาษี จึงไม่ต้องส่งเป็น e-Tax Invoice"));
    }
    let co = company(st).await;
    let cs = |k: &str| co[k].as_str().unwrap_or("").to_string();
    let seller_tax = cs("tax_id");
    if seller_tax.len() != 13 {
        return Err(bad("กรุณาตั้งเลขประจำตัวผู้เสียภาษีของกิจการ (13 หลัก) ที่ บัญชีและภาษี → กิจการ / ปิดงวด"));
    }
    let seller_email = setting(&st.db, "company_email").await.and_then(|v| v.as_str().map(String::from));
    let buyer_email: Option<String> = sqlx::query_scalar("SELECT email FROM customers WHERE id = ?").bind(d.customer_id).fetch_optional(&st.db).await?.flatten();
    let seller = party("SellerTradeParty", &Party { name: &cs("name"), tax_id: Some(&seller_tax), branch: branch_code(Some(&cs("branch"))), address: &cs("address"), email: seller_email });
    let buyer = party(
        "BuyerTradeParty",
        &Party { name: &d.customer_name, tax_id: d.customer_tax_id.as_deref(), branch: branch_code(d.customer_branch.as_deref()), address: d.customer_address.as_deref().unwrap_or(""), email: buyer_email },
    );
    // the document a note / receipt refers to
    let reference = match d.reference_id {
        Some(r) => {
            let o = load(&st.db, r).await?;
            format!(
                "<ram:AdditionalReferencedDocument><ram:IssuerAssignedID>{}</ram:IssuerAssignedID><ram:IssueDateTime>{}</ram:IssueDateTime><ram:ReferenceTypeCode>{}</ram:ReferenceTypeCode></ram:AdditionalReferencedDocument>",
                x(o.doc_no.as_deref().unwrap_or("")),
                date_time(o.doc_date),
                if o.doc_type == "invoice" { "T02" } else { "T01" }
            )
        }
        None => String::new(),
    };
    let rate = if d.vat_mode == "none" { Decimal::ZERO } else { d.vat_rate };
    // lines
    let ls = lines(&st.db, d.id).await?;
    let mut items = String::new();
    let line_total: Decimal;
    if d.doc_type == "receipt" {
        line_total = d.total;
        items.push_str(&format!(
            "<ram:IncludedSupplyChainTradeLineItem><ram:AssociatedDocumentLineDocument><ram:LineID>1</ram:LineID></ram:AssociatedDocumentLineDocument>\
             <ram:SpecifiedTradeProduct><ram:Name>ชำระตามเอกสารอ้างอิง</ram:Name></ram:SpecifiedTradeProduct>\
             <ram:SpecifiedLineTradeAgreement><ram:GrossPriceProductTradePrice>{}</ram:GrossPriceProductTradePrice></ram:SpecifiedLineTradeAgreement>\
             <ram:SpecifiedLineTradeDelivery><ram:BilledQuantity unitCode=\"C62\">1</ram:BilledQuantity></ram:SpecifiedLineTradeDelivery>\
             <ram:SpecifiedLineTradeSettlement><ram:SpecifiedTradeSettlementLineMonetarySummation>{}{}</ram:SpecifiedTradeSettlementLineMonetarySummation></ram:SpecifiedLineTradeSettlement>\
             </ram:IncludedSupplyChainTradeLineItem>",
            amt("ChargeAmount", d.total),
            amt("NetLineTotalAmount", d.total),
            amt("NetIncludingTaxesLineTotalAmount", d.total)
        ));
    } else {
        let reqs: Vec<LineReq> = ls
            .iter()
            .map(|l| LineReq {
                product_id: l.product_id,
                description: l.description.clone(),
                qty: l.qty,
                unit: l.unit.clone(),
                unit_price: l.unit_price,
                discount_pct: l.discount_pct,
                vat_exempt: l.vat_exempt,
            })
            .collect();
        let t = totals(&reqs, d.discount, &d.vat_mode, rate, Decimal::ZERO);
        line_total = t.subtotal;
        for (i, (l, net)) in ls.iter().zip(&t.net_lines).enumerate() {
            let lrate = if l.vat_exempt { Decimal::ZERO } else { rate };
            let lvat = r2(*net * lrate / dec!(100));
            let disc = r2(l.qty * l.unit_price) - l.amount;
            items.push_str(&format!(
                "<ram:IncludedSupplyChainTradeLineItem><ram:AssociatedDocumentLineDocument><ram:LineID>{}</ram:LineID></ram:AssociatedDocumentLineDocument>\
                 <ram:SpecifiedTradeProduct>{}<ram:Name>{}</ram:Name></ram:SpecifiedTradeProduct>\
                 <ram:SpecifiedLineTradeAgreement><ram:GrossPriceProductTradePrice>{}</ram:GrossPriceProductTradePrice></ram:SpecifiedLineTradeAgreement>\
                 <ram:SpecifiedLineTradeDelivery><ram:BilledQuantity unitCode=\"C62\">{}</ram:BilledQuantity></ram:SpecifiedLineTradeDelivery>\
                 <ram:SpecifiedLineTradeSettlement><ram:ApplicableTradeTax><ram:TypeCode>{}</ram:TypeCode><ram:CalculatedRate>{}</ram:CalculatedRate>{}{}</ram:ApplicableTradeTax>{}\
                 <ram:SpecifiedTradeSettlementLineMonetarySummation>{}{}{}</ram:SpecifiedTradeSettlementLineMonetarySummation></ram:SpecifiedLineTradeSettlement>\
                 </ram:IncludedSupplyChainTradeLineItem>",
                i + 1,
                l.sku.as_deref().map(|s| format!("<ram:ID>{}</ram:ID>", x(s))).unwrap_or_default(),
                x(&l.description),
                amt("ChargeAmount", l.unit_price),
                l.qty.normalize(),
                if l.vat_exempt { "FRE" } else { "VAT" },
                lrate.normalize(),
                amt("BasisAmount", *net),
                amt("CalculatedAmount", lvat),
                if disc > Decimal::ZERO {
                    format!("<ram:SpecifiedTradeAllowanceCharge><ram:ChargeIndicator>false</ram:ChargeIndicator>{}</ram:SpecifiedTradeAllowanceCharge>", amt("ActualAmount", disc))
                } else {
                    String::new()
                },
                amt("TaxTotalAmount", lvat),
                amt("NetLineTotalAmount", *net),
                amt("NetIncludingTaxesLineTotalAmount", *net + lvat),
            ));
        }
    }
    let (base, vat) = if d.doc_type == "receipt" { (d.total, Decimal::ZERO) } else { (d.vat_base + d.exempt_amount, d.vat_amount) };
    let is_note = ["credit_note", "debit_note"].contains(&d.doc_type.as_str());
    let purpose = if is_note {
        format!(
            "<ram:Purpose>{}</ram:Purpose><ram:PurposeCode>{}</ram:PurposeCode>",
            x(d.reason.as_deref().unwrap_or("")),
            if d.doc_type == "credit_note" { "CDNG99" } else { "DBNG99" }
        )
    } else {
        String::new()
    };
    let note_amounts = if is_note {
        amt("OriginalInformationAmount", d.ref_original.unwrap_or_default())
    } else {
        String::new()
    };
    let difference = if is_note { amt("DifferenceInformationAmount", d.total - d.vat_amount) } else { String::new() };
    let header_allowance = if d.discount > Decimal::ZERO {
        format!("<ram:SpecifiedTradeAllowanceCharge><ram:ChargeIndicator>false</ram:ChargeIndicator>{}</ram:SpecifiedTradeAllowanceCharge>", amt("ActualAmount", d.discount))
    } else {
        String::new()
    };
    let due = d
        .due_date
        .map(|dd| format!("<ram:SpecifiedTradePaymentTerms><ram:DueDateDateTime>{}</ram:DueDateDateTime></ram:SpecifiedTradePaymentTerms>", date_time(dd)))
        .unwrap_or_default();
    let ns = format!("urn:etda:uncefact:data:standard:{root}_CrossIndustryInvoice:2");
    let ram = format!("urn:etda:uncefact:data:standard:{root}_ReusableAggregateBusinessInformationEntity:2");
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<rsm:{root}_CrossIndustryInvoice xmlns:rsm=\"{ns}\" xmlns:ram=\"{ram}\">\
<rsm:ExchangedDocumentContext><ram:GuidelineSpecifiedDocumentContextParameter><ram:ID schemeAgencyID=\"ETDA\" schemeVersionID=\"v2.0\">ER3-2560</ram:ID></ram:GuidelineSpecifiedDocumentContextParameter></rsm:ExchangedDocumentContext>\
<rsm:ExchangedDocument><ram:ID>{no}</ram:ID><ram:Name>{name}</ram:Name><ram:TypeCode>{code}</ram:TypeCode><ram:IssueDateTime>{issue}</ram:IssueDateTime>{purpose}<ram:CreationDateTime>{created}</ram:CreationDateTime></rsm:ExchangedDocument>\
<rsm:SupplyChainTradeTransaction>\
<ram:ApplicableHeaderTradeAgreement>{seller}{buyer}{reference}</ram:ApplicableHeaderTradeAgreement>\
<ram:ApplicableHeaderTradeDelivery/>\
<ram:ApplicableHeaderTradeSettlement><ram:InvoiceCurrencyCode listID=\"ISO 4217 3A\">THB</ram:InvoiceCurrencyCode>\
<ram:ApplicableTradeTax><ram:TypeCode>VAT</ram:TypeCode><ram:CalculatedRate>{rate}</ram:CalculatedRate>{basis}{calc}</ram:ApplicableTradeTax>\
{allowance}{due}<ram:SpecifiedTradeSettlementHeaderMonetarySummation>{orig}{line}{diff}{allow_total}{tax_basis}{tax_total}{grand}</ram:SpecifiedTradeSettlementHeaderMonetarySummation>\
</ram:ApplicableHeaderTradeSettlement>{items}</rsm:SupplyChainTradeTransaction></rsm:{root}_CrossIndustryInvoice>\n",
        no = x(d.doc_no.as_deref().unwrap_or("")),
        issue = date_time(d.doc_date),
        created = Utc::now().format("%Y-%m-%dT%H:%M:%S"),
        rate = rate.normalize(),
        basis = amt("BasisAmount", base),
        calc = amt("CalculatedAmount", vat),
        allowance = header_allowance,
        orig = note_amounts,
        line = amt("LineTotalAmount", line_total),
        diff = difference,
        allow_total = amt("AllowanceTotalAmount", d.discount),
        tax_basis = amt("TaxBasisTotalAmount", base),
        tax_total = amt("TaxTotalAmount", vat),
        grand = amt("GrandTotalAmount", d.total),
    ))
}

fn xml_response(name: &str, body: String) -> Response {
    (
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8".to_string()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\""))],
        body,
    )
        .into_response()
}

async fn one(State(st): State<AppState>, u: AuthUser, Path(id): Path<i64>) -> AppResult<Response> {
    u.need_any(&["sales.view", "sales.manage", "accounting.view"])?;
    let d = load(&st.db, id).await?;
    let xml = build_xml(&st, &d).await?;
    audit(&st, Some(&u), "export_etax", "sales_doc", id, json!({ "doc_no": d.doc_no })).await;
    Ok(xml_response(&format!("{}.xml", d.doc_no.as_deref().unwrap_or("doc")), xml))
}

#[derive(Deserialize)]
struct MonthQ {
    year: Option<i32>,
    month: Option<u32>,
}

/// Every e-Tax document issued in a month (ZIP of XML files + an index), for upload to a service provider.
async fn month_zip(State(st): State<AppState>, u: AuthUser, Query(q): Query<MonthQ>) -> AppResult<Response> {
    u.need_any(&["sales.manage", "accounting.view", "accounting.manage"])?;
    let today = local_today(st.cfg.tz_offset_min);
    let start = NaiveDate::from_ymd_opt(q.year.unwrap_or(chrono::Datelike::year(&today)), q.month.unwrap_or(chrono::Datelike::month(&today)), 1)
        .ok_or_else(|| bad("เดือน/ปีไม่ถูกต้อง"))?;
    let end = start.checked_add_months(chrono::Months::new(1)).unwrap().pred_opt().unwrap();
    let ids: Vec<(i64,)> = sqlx::query_as(
        "SELECT id FROM sales_docs WHERE doc_no IS NOT NULL AND status <> 'void' AND doc_date BETWEEN ? AND ?
            AND (doc_type IN ('receipt', 'credit_note', 'debit_note') OR (doc_type = 'invoice' AND vat_mode <> 'none'))
          ORDER BY doc_date, doc_no",
    )
    .bind(start)
    .bind(end)
    .fetch_all(&st.db)
    .await?;
    if ids.is_empty() {
        return Err(AppError::NotFound);
    }
    let mut files = Vec::new();
    let mut index = String::from("\u{feff}doc_no,type,date,customer,tax_id,total\n");
    for (id,) in ids {
        let d = load(&st.db, id).await?;
        let xml = build_xml(&st, &d).await?;
        let no = d.doc_no.clone().unwrap_or_default();
        index.push_str(&format!(
            "{},{},{},{},{},{:.2}\n",
            crate::util::csv_field(&no),
            d.doc_type,
            d.doc_date,
            crate::util::csv_field(&d.customer_name),
            crate::util::csv_field(d.customer_tax_id.as_deref().unwrap_or("")),
            d.total
        ));
        files.push((format!("{no}.xml"), xml.into_bytes()));
    }
    files.push(("index.csv".into(), index.into_bytes()));
    audit(&st, Some(&u), "export_etax", "sales_docs", start.to_string(), json!({ "files": files.len() - 1 })).await;
    Ok((
        [(header::CONTENT_TYPE, "application/zip".to_string()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"etax-{}.zip\"", start.format("%Y-%m")))],
        crate::xlsx::zip_store(&files),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_and_postcode() {
        assert_eq!(branch_code(Some("สำนักงานใหญ่")), "00000");
        assert_eq!(branch_code(Some("สาขา 00012")), "00012");
        assert_eq!(branch_code(None), "00000");
        assert_eq!(postcode("99 ถนนสีลม เขตบางรัก กรุงเทพฯ 10500").as_deref(), Some("10500"));
        assert_eq!(postcode("ไม่มี"), None);
        assert_eq!(x("A&B <c>"), "A&amp;B &lt;c&gt;");
    }
}
