//! Credit notes (ใบลดหนี้, Revenue Code s.86/9) and debit notes (ใบเพิ่มหนี้, s.86/10)
//! against an issued tax invoice: reduce / increase what the customer owes and the
//! output VAT of the month the note is issued, optionally take returned goods back into stock.

use axum::{
    extract::{Path, State},
    routing::post,
    Json, Router,
};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    auth::{audit, AuthUser},
    erp::{self, Acc, Line},
    error::{bad, AppError, AppResult},
    routes::{
        inventory::{reverse_moves, stock_in, Move},
        sales::{line_amount, refresh_paid, totals, DocRow, LineReq},
    },
    state::AppState,
    util::local_today,
};

pub fn routes() -> Router<AppState> {
    Router::new().route("/sales/docs/{id}/notes", post(create_note))
}

#[derive(Deserialize)]
struct NoteLine {
    product_id: Option<i64>,
    description: String,
    qty: Decimal,
    unit: Option<String>,
    unit_price: Decimal,
    #[serde(default)]
    discount_pct: Decimal,
    #[serde(default)]
    vat_exempt: bool,
    /// credit note: goods returned into stock
    #[serde(default)]
    return_stock: bool,
}

impl NoteLine {
    fn line(&self) -> LineReq {
        LineReq {
            product_id: self.product_id,
            description: self.description.clone(),
            qty: self.qty,
            unit: self.unit.clone(),
            unit_price: self.unit_price,
            discount_pct: self.discount_pct,
            vat_exempt: self.vat_exempt,
        }
    }
}

#[derive(Deserialize)]
struct NoteReq {
    /// credit | debit
    kind: String,
    reason: String,
    doc_date: Option<NaiveDate>,
    lines: Vec<NoteLine>,
}

/// Value of the invoice before VAT after all issued notes so far.
async fn current_value(tx: &mut erp::Tx<'_>, inv: &DocRow) -> AppResult<Decimal> {
    let adj: Decimal = sqlx::query_scalar(
        "SELECT COALESCE(SUM(CASE doc_type WHEN 'credit_note' THEN vat_amount - total ELSE total - vat_amount END), 0)
           FROM sales_docs WHERE reference_id = ? AND doc_type IN ('credit_note', 'debit_note') AND status = 'issued'",
    )
    .bind(inv.id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(inv.total - inv.vat_amount + adj)
}

async fn create_note(State(st): State<AppState>, u: AuthUser, Path(invoice): Path<i64>, Json(r): Json<NoteReq>) -> AppResult<Json<Value>> {
    u.need("sales.manage")?;
    let credit = match r.kind.as_str() {
        "credit" => true,
        "debit" => false,
        _ => return Err(bad("ชนิดต้องเป็นใบลดหนี้ (credit) หรือใบเพิ่มหนี้ (debit)")),
    };
    if r.reason.trim().is_empty() {
        return Err(bad("กรุณาระบุเหตุผล (กฎหมายกำหนดให้แสดงในใบลดหนี้ / ใบเพิ่มหนี้)"));
    }
    if r.lines.is_empty() || r.lines.len() > 200 {
        return Err(bad("ต้องมีรายการ 1-200 บรรทัด"));
    }
    for l in &r.lines {
        if l.description.trim().is_empty() || l.qty <= Decimal::ZERO || l.unit_price < Decimal::ZERO || !(Decimal::ZERO..=dec!(100)).contains(&l.discount_pct) {
            return Err(bad("ทุกบรรทัดต้องมีรายละเอียด จำนวนมากกว่า 0 และราคาไม่ติดลบ"));
        }
        if l.return_stock && (!credit || l.product_id.is_none()) {
            return Err(bad("รับคืนสินค้าเข้าคลังได้เฉพาะใบลดหนี้ของรายการที่เป็นสินค้า"));
        }
    }
    let date = r.doc_date.unwrap_or_else(|| local_today(st.cfg.tz_offset_min));
    let mut tx = st.db.begin().await?;
    let inv: DocRow = sqlx::query_as(&format!("{} WHERE d.id = ? FOR UPDATE", super::sales::DOC_SELECT))
        .bind(invoice)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(AppError::NotFound)?;
    if inv.doc_type != "invoice" || !["issued", "partial", "paid"].contains(&inv.status.as_str()) {
        return Err(bad("ออกใบลดหนี้ / ใบเพิ่มหนี้ได้เฉพาะใบกำกับภาษีที่ออกแล้วและไม่ถูกยกเลิก"));
    }
    if date < inv.doc_date {
        return Err(bad("วันที่ต้องไม่ก่อนวันที่ของใบกำกับภาษีเดิม"));
    }
    let reqs: Vec<LineReq> = r.lines.iter().map(NoteLine::line).collect();
    let t = totals(&reqs, Decimal::ZERO, &inv.vat_mode, inv.vat_rate, Decimal::ZERO);
    let original = current_value(&mut tx, &inv).await?;
    let difference = t.total - t.vat;
    if credit && difference > original {
        return Err(bad(format!("ลดหนี้ได้ไม่เกินมูลค่าคงเหลือของใบกำกับภาษี ({})", erp::fmt_money(original))));
    }
    // returned quantity per product may not exceed what the invoice sold (minus earlier returns)
    for l in r.lines.iter().filter(|l| l.return_stock) {
        let p = l.product_id.unwrap();
        let sold: Decimal = sqlx::query_scalar("SELECT COALESCE(SUM(qty), 0) FROM sales_doc_lines WHERE doc_id = ? AND product_id = ?")
            .bind(invoice)
            .bind(p)
            .fetch_one(&mut *tx)
            .await?;
        let returned: Decimal = sqlx::query_scalar(
            "SELECT COALESCE(SUM(l.qty), 0) FROM sales_doc_lines l JOIN sales_docs n ON n.id = l.doc_id
              WHERE n.reference_id = ? AND n.doc_type = 'credit_note' AND n.status = 'issued' AND l.product_id = ? AND l.return_stock = 1",
        )
        .bind(invoice)
        .bind(p)
        .fetch_one(&mut *tx)
        .await?;
        let asked: Decimal = r.lines.iter().filter(|x| x.return_stock && x.product_id == Some(p)).map(|x| x.qty).sum();
        if asked + returned > sold {
            return Err(bad(format!("\"{}\" รับคืนเกินจำนวนที่ขาย (ขาย {}, คืนแล้ว {})", l.description, sold.normalize(), returned.normalize())));
        }
    }
    let (doc_type, prefix) = if credit { ("credit_note", "CN") } else { ("debit_note", "DN") };
    let no = erp::next_doc_no(&mut tx, prefix, date).await?;
    let corrected = if credit { original - difference } else { original + difference };
    let id = sqlx::query(
        "INSERT INTO sales_docs (doc_type, doc_no, doc_date, customer_id, customer_name, customer_tax_id, customer_branch, customer_address,
            reference_id, warehouse_id, vat_mode, vat_rate, subtotal, discount, vat_base, exempt_amount, vat_amount, total, status, reason,
            ref_original, ref_corrected, created_by, issued_at)
         VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,0,?,?,?,?,'issued',?,?,?,?,UTC_TIMESTAMP())",
    )
    .bind(doc_type)
    .bind(&no)
    .bind(date)
    .bind(inv.customer_id)
    .bind(&inv.customer_name)
    .bind(&inv.customer_tax_id)
    .bind(&inv.customer_branch)
    .bind(&inv.customer_address)
    .bind(invoice)
    .bind(inv.warehouse_id)
    .bind(&inv.vat_mode)
    .bind(inv.vat_rate)
    .bind(t.subtotal)
    .bind(t.vat_base)
    .bind(t.exempt)
    .bind(t.vat)
    .bind(t.total)
    .bind(r.reason.trim().chars().take(500).collect::<String>())
    .bind(original)
    .bind(corrected)
    .bind(u.id())
    .execute(&mut *tx)
    .await?
    .last_insert_id() as i64;
    for (i, l) in r.lines.iter().enumerate() {
        sqlx::query(
            "INSERT INTO sales_doc_lines (doc_id, product_id, description, qty, unit, unit_price, discount_pct, vat_exempt, return_stock, amount, sort)
             VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(id)
        .bind(l.product_id)
        .bind(l.description.trim().chars().take(500).collect::<String>())
        .bind(l.qty)
        .bind(l.unit.as_deref().map(str::trim).filter(|s| !s.is_empty()))
        .bind(l.unit_price)
        .bind(l.discount_pct)
        .bind(l.vat_exempt)
        .bind(l.return_stock)
        .bind(line_amount(&l.line()))
        .bind(i as i32)
        .execute(&mut *tx)
        .await?;
    }
    let inv_no = inv.doc_no.clone().unwrap_or_default();
    let mut out: Vec<Line> = Vec::new();
    if credit {
        out.push(Line::dr(Acc::Role("sales_returns"), difference).memo(format!("ลดหนี้ {inv_no}: {}", r.reason.trim())));
        out.push(Line::dr(Acc::Role("vat_output"), t.vat).memo(format!("ภาษีขายลดลง {no}")));
        out.push(Line::cr(Acc::Role("ar"), t.total).party("customer", inv.customer_id).memo(format!("{no} {}", inv.customer_name)));
        // goods back into stock at the cost they left with
        let wh = match inv.warehouse_id {
            Some(w) => w,
            None => super::inventory::default_warehouse(&mut *tx).await?,
        };
        let mut back = Decimal::ZERO;
        for l in r.lines.iter().filter(|l| l.return_stock) {
            let p = l.product_id.unwrap();
            let track: bool = sqlx::query_scalar("SELECT track_stock FROM products WHERE id = ?").bind(p).fetch_one(&mut *tx).await?;
            if !track {
                continue;
            }
            let (q, v): (Decimal, Decimal) = sqlx::query_as(
                "SELECT COALESCE(SUM(-qty), 0), COALESCE(SUM(-value), 0) FROM stock_moves WHERE source = 'sales_invoice' AND source_id = ? AND product_id = ?",
            )
            .bind(invoice)
            .bind(p)
            .fetch_one(&mut *tx)
            .await?;
            let cost = if q > Decimal::ZERO {
                v / q
            } else {
                sqlx::query_scalar("SELECT avg_cost FROM products WHERE id = ?").bind(p).fetch_one(&mut *tx).await?
            };
            back += stock_in(
                &mut tx,
                Move { date, product: p, warehouse: wh, qty: l.qty, source: "sales_return", source_id: Some(id), note: Some(format!("รับคืน {no}")), user: Some(u.id()) },
                cost,
            )
            .await?;
        }
        if back > Decimal::ZERO {
            out.push(Line::dr(Acc::Role("inventory"), back).memo(format!("รับคืนสินค้า {no}")));
            out.push(Line::cr(Acc::Role("cogs"), back));
        }
    } else {
        out.push(Line::dr(Acc::Role("ar"), t.total).party("customer", inv.customer_id).memo(format!("{no} {}", inv.customer_name)));
        for (l, net) in r.lines.iter().zip(&t.net_lines) {
            let acc = match l.product_id {
                Some(p) => {
                    let (rev, kind): (Option<i64>, String) = sqlx::query_as("SELECT revenue_account_id, kind FROM products WHERE id = ?").bind(p).fetch_one(&mut *tx).await?;
                    rev.map(Acc::Id).unwrap_or(Acc::Role(if kind == "service" { "service_revenue" } else { "sales" }))
                }
                None => Acc::Role("sales"),
            };
            out.push(Line::cr(acc, *net).memo(l.description.chars().take(120).collect::<String>()));
        }
        out.push(Line::cr(Acc::Role("vat_output"), t.vat).memo(format!("ภาษีขายเพิ่ม {no}")));
    }
    let source = if credit { "sales_credit_note" } else { "sales_debit_note" };
    let label = if credit { "ใบลดหนี้" } else { "ใบเพิ่มหนี้" };
    let je = erp::post(&mut tx, date, &format!("{label} {no} อ้างอิง {inv_no}"), source, Some(id), out, Some(u.id())).await?;
    sqlx::query("UPDATE sales_docs SET journal_entry_id = ? WHERE id = ?").bind(je).bind(id).execute(&mut *tx).await?;
    sqlx::query("UPDATE sales_docs SET adjustments = adjustments + ? WHERE id = ?")
        .bind(if credit { -t.total } else { t.total })
        .bind(invoice)
        .execute(&mut *tx)
        .await?;
    refresh_paid(&mut tx, invoice).await?;
    tx.commit().await?;
    audit(&st, Some(&u), "issue", "sales_doc", id, json!({ "doc_no": no, "invoice": inv_no, "total": t.total, "kind": r.kind })).await;
    Ok(Json(json!({ "id": id, "doc_no": no, "total": t.total, "vat": t.vat, "original": original, "corrected": corrected, "journal_entry_id": je })))
}

/// Cancels a credit / debit note: reverses its posting, its stock returns and its effect on the invoice.
pub async fn void_note(st: &AppState, u: &AuthUser, id: i64) -> AppResult<Json<Value>> {
    let today = local_today(st.cfg.tz_offset_min);
    let mut tx = st.db.begin().await?;
    let n: Option<(String, String, Option<i64>, Decimal)> =
        sqlx::query_as("SELECT doc_type, status, reference_id, total FROM sales_docs WHERE id = ? FOR UPDATE").bind(id).fetch_optional(&mut *tx).await?;
    let (kind, status, invoice, total) = n.ok_or(AppError::NotFound)?;
    if status != "issued" {
        return Err(bad("เอกสารนี้ถูกยกเลิกแล้ว"));
    }
    let credit = kind == "credit_note";
    erp::void_entries(&mut tx, if credit { "sales_credit_note" } else { "sales_debit_note" }, id).await?;
    if credit {
        reverse_moves(&mut tx, "sales_return", id, "sales_return_void", today, Some(u.id())).await?;
    }
    sqlx::query("UPDATE sales_docs SET status = 'void' WHERE id = ?").bind(id).execute(&mut *tx).await?;
    if let Some(inv) = invoice {
        sqlx::query("UPDATE sales_docs SET adjustments = adjustments - ? WHERE id = ?")
            .bind(if credit { -total } else { total })
            .bind(inv)
            .execute(&mut *tx)
            .await?;
        refresh_paid(&mut tx, inv).await?;
    }
    tx.commit().await?;
    audit(st, Some(u), "void", "sales_doc", id, json!({ "kind": kind })).await;
    Ok(Json(json!({ "ok": true })))
}

