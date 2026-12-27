FORM write_journal USING pv_material TYPE zhire_stock-material
                         pv_quantity TYPE zhire_stock-quantity.

  DATA ls_journal TYPE zhire_journal.

  ls_journal-material = pv_material.
  ls_journal-quantity = pv_quantity.
  ls_journal-posted_on = sy-datum.
  INSERT (gc_journal) FROM ls_journal.

ENDFORM.
