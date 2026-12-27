CLASS zcl_hire_fee DEFINITION
  PUBLIC
  ABSTRACT
  CREATE PUBLIC.

  PUBLIC SECTION.
    CLASS-METHODS create
      IMPORTING
        !iv_mode      TYPE c
      RETURNING
        VALUE(ro_fee) TYPE REF TO zcl_hire_fee.
    METHODS charge
      IMPORTING
        !is_contract TYPE zhire_contract.

  PROTECTED SECTION.
    METHODS amount
          ABSTRACT
      IMPORTING
        !is_contract     TYPE zhire_contract
      RETURNING
        VALUE(rv_amount) TYPE zhire_invoice-amount.
    METHODS store
          ABSTRACT
      IMPORTING
        !is_contract TYPE zhire_contract
        !iv_amount   TYPE zhire_invoice-amount.
  PRIVATE SECTION.
ENDCLASS.



CLASS zcl_hire_fee IMPLEMENTATION.


  METHOD charge.

    DATA lv_amount TYPE zhire_invoice-amount.

    lv_amount = amount( is_contract ).
    IF lv_amount > 0.
      store( is_contract = is_contract
             iv_amount   = lv_amount ).
    ENDIF.

  ENDMETHOD.


  METHOD create.

    IF iv_mode = zcl_hire_return=>gc_mode-lost.
      CREATE OBJECT ro_fee TYPE zcl_hire_fee_lost.
    ELSE.
      CREATE OBJECT ro_fee TYPE zcl_hire_fee_late.
    ENDIF.

  ENDMETHOD.
ENDCLASS.
