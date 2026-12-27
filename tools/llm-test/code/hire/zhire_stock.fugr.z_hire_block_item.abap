FUNCTION z_hire_block_item.
*"----------------------------------------------------------------------
*"*"Local Interface:
*"  IMPORTING
*"     VALUE(IV_CONTRACT) TYPE  ZHIRE_CONTRACT-CONTRACT
*"----------------------------------------------------------------------

  DATA ls_block TYPE zhire_block.

  ls_block-contract = iv_contract.
  INSERT zhire_block FROM ls_block.

ENDFUNCTION.
