CLASS zcl_hire_fee_late DEFINITION
  PUBLIC
  INHERITING FROM zcl_hire_fee
  CREATE PUBLIC.

  PUBLIC SECTION.
  PROTECTED SECTION.
    METHODS amount
        REDEFINITION.
    METHODS store
        REDEFINITION.
  PRIVATE SECTION.
ENDCLASS.



CLASS zcl_hire_fee_late IMPLEMENTATION.


  METHOD amount.

    IF sy-datum > is_contract-due_on.
      rv_amount = ( sy-datum - is_contract-due_on ) * is_contract-day_rate.
    ENDIF.

  ENDMETHOD.


  METHOD store.

    DATA ls_invoice TYPE zhire_invoice.

    ls_invoice-contract = is_contract-contract.
    ls_invoice-created_on = sy-datum.
    ls_invoice-amount = iv_amount.
    MODIFY zhire_invoice FROM ls_invoice.

  ENDMETHOD.
ENDCLASS.
