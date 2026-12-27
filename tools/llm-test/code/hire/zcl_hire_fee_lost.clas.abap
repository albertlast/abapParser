CLASS zcl_hire_fee_lost DEFINITION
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



CLASS zcl_hire_fee_lost IMPLEMENTATION.


  METHOD amount.

    SELECT SINGLE price FROM zhire_price INTO rv_amount
      WHERE material = is_contract-material.

  ENDMETHOD.


  METHOD store.

    DATA ls_claim TYPE zhire_claim.

    ls_claim-contract = is_contract-contract.
    ls_claim-amount = iv_amount.
    INSERT zhire_claim FROM ls_claim.

  ENDMETHOD.
ENDCLASS.
