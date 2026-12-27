CLASS zcl_hire_return DEFINITION
  PUBLIC
  CREATE PUBLIC.

  PUBLIC SECTION.
    CONSTANTS:
      BEGIN OF gc_mode,
        full     TYPE c LENGTH 1 VALUE 'F',
        partial  TYPE c LENGTH 1 VALUE 'P',
        simulate TYPE c LENGTH 1 VALUE 'S',
        lost     TYPE c LENGTH 1 VALUE 'L',
        correct  TYPE c LENGTH 1 VALUE 'C',
        legacy   TYPE c LENGTH 1 VALUE 'O',
      END OF gc_mode.

    METHODS constructor
      IMPORTING
        !iv_plant TYPE zhire_contract-plant.
    METHODS process
      IMPORTING
        !iv_contract TYPE zhire_contract-contract
        !iv_mode     TYPE c
      RAISING
        zcx_hire.

  PROTECTED SECTION.
  PRIVATE SECTION.
    DATA mv_plant TYPE zhire_contract-plant.
    DATA mo_closer TYPE REF TO zcl_hire_closer.

    METHODS read_contract
      IMPORTING
        !iv_contract       TYPE zhire_contract-contract
      RETURNING
        VALUE(rs_contract) TYPE zhire_contract.
    METHODS check_items
      IMPORTING
        !is_contract TYPE zhire_contract
      RAISING
        zcx_hire.
    METHODS charge_fees
      IMPORTING
        !is_contract TYPE zhire_contract
        !iv_mode     TYPE c.
ENDCLASS.



CLASS zcl_hire_return IMPLEMENTATION.


  METHOD charge_fees.

    DATA lo_fee TYPE REF TO zcl_hire_fee.

    lo_fee = zcl_hire_fee=>create( iv_mode ).
    lo_fee->charge( is_contract ).

  ENDMETHOD.


  METHOD check_items.

    " work list of the open items, named like the table it comes from
    DATA zhire_item TYPE STANDARD TABLE OF zhire_item WITH DEFAULT KEY.
    DATA ls_item TYPE zhire_item.

    SELECT * FROM zhire_item INTO TABLE zhire_item
      WHERE contract = is_contract-contract.

    DELETE zhire_item WHERE returned = abap_true.

    LOOP AT zhire_item INTO ls_item.
      ls_item-returned = abap_true.
      MODIFY zhire_item FROM ls_item.
    ENDLOOP.

    IF zhire_item IS INITIAL.
      RAISE EXCEPTION TYPE zcx_hire.
    ENDIF.

  ENDMETHOD.


  METHOD constructor.

    mv_plant = iv_plant.
    CREATE OBJECT mo_closer.

  ENDMETHOD.


  METHOD process.

    DATA ls_contract TYPE zhire_contract.

    ls_contract = read_contract( iv_contract ).
    IF ls_contract IS INITIAL.
      RAISE EXCEPTION TYPE zcx_hire.
    ENDIF.

    check_items( ls_contract ).

    CASE iv_mode.
      WHEN gc_mode-simulate.
        RETURN.
      WHEN gc_mode-full OR gc_mode-partial.
        CALL FUNCTION 'Z_HIRE_POST_STOCK'
          EXPORTING
            iv_material = ls_contract-material
            iv_plant    = mv_plant
            iv_quantity = ls_contract-quantity.
        charge_fees( is_contract = ls_contract
                     iv_mode     = iv_mode ).
      WHEN gc_mode-lost.
        charge_fees( is_contract = ls_contract
                     iv_mode     = iv_mode ).
      WHEN gc_mode-correct.
        " stock and fees were posted with the first return
      WHEN OTHERS.
        IF iv_mode <> gc_mode-legacy.
          RAISE EXCEPTION TYPE zcx_hire.
        ENDIF.
    ENDCASE.

    mo_closer->close( is_contract = ls_contract
                      iv_mode     = iv_mode ).

  ENDMETHOD.


  METHOD read_contract.

    SELECT SINGLE * FROM zhire_contract INTO rs_contract
      WHERE contract = iv_contract
      AND plant = mv_plant.

  ENDMETHOD.
ENDCLASS.
