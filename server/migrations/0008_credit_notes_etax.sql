-- Credit / debit notes (Revenue Code s.86/9, 86/10) and e-Tax Invoice export.

ALTER TABLE sales_docs
  -- credit_note / debit_note: why the original invoice is corrected (printed on the note)
  ADD COLUMN reason VARCHAR(500) NULL AFTER note,
  -- on an invoice: issued debit notes - credit notes (changes what the customer owes)
  ADD COLUMN adjustments DECIMAL(15,2) NOT NULL DEFAULT 0 AFTER paid_amount,
  -- on a note: value of the original invoice before / after this correction (before VAT)
  ADD COLUMN ref_original DECIMAL(15,2) NULL AFTER adjustments,
  ADD COLUMN ref_corrected DECIMAL(15,2) NULL AFTER ref_original;

ALTER TABLE sales_doc_lines
  -- credit note line: the goods come back into stock
  ADD COLUMN return_stock TINYINT(1) NOT NULL DEFAULT 0 AFTER vat_exempt;

INSERT INTO accounts (code, name, type, system_role) VALUES
 ('4150', 'รับคืนสินค้าและลดหนี้', 'revenue', 'sales_returns');
