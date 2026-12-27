CLASS zcl_hire_closer DEFINITION
  PUBLIC
  CREATE PUBLIC.

  PUBLIC SECTION.
    METHODS close
      IMPORTING
        !is_contract TYPE zhire_contract
        !iv_mode     TYPE c.
    METHODS reopen
      IMPORTING
        !iv_contract TYPE zhire_contract-contract.

  PROTECTED SECTION.
  PRIVATE SECTION.
    METHODS set_status
      IMPORTING
        !iv_contract TYPE zhire_contract-contract
        !iv_status   TYPE zhire_contract-status.
    METHODS archive
      IMPORTING
        !is_contract TYPE zhire_contract
        !iv_mode     TYPE c.
ENDCLASS.



CLASS zcl_hire_closer IMPLEMENTATION.


  METHOD archive.

    DATA ls_arch TYPE zhire_arch.

    " a lost item stays open for the insurance
    CHECK iv_mode <> zcl_hire_return=>gc_mode-lost.

    MOVE-CORRESPONDING is_contract TO ls_arch.
    ls_arch-closed_on = sy-datum.
    INSERT zhire_arch FROM ls_arch.

  ENDMETHOD.


  METHOD close.

    IF iv_mode = zcl_hire_return=>gc_mode-partial.
      set_status( iv_contract = is_contract-contract
                  iv_status   = 'P' ).
      RETURN.
    ENDIF.

    set_status( iv_contract = is_contract-contract
                iv_status   = 'C' ).
    archive( is_contract = is_contract
             iv_mode     = iv_mode ).

  ENDMETHOD.


  METHOD reopen.

    set_status( iv_contract = iv_contract
                iv_status   = 'O' ).
    DELETE FROM zhire_block WHERE contract = iv_contract.

  ENDMETHOD.


  METHOD set_status.

    UPDATE zhire_contract SET status = iv_status
      WHERE contract = iv_contract.

  ENDMETHOD.
ENDCLASS.
