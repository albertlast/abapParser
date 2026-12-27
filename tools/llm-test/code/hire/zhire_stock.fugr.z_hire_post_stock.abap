FUNCTION z_hire_post_stock.
*"----------------------------------------------------------------------
*"*"Local Interface:
*"  IMPORTING
*"     VALUE(IV_MATERIAL) TYPE  ZHIRE_STOCK-MATERIAL
*"     VALUE(IV_PLANT) TYPE  ZHIRE_STOCK-PLANT
*"     VALUE(IV_QUANTITY) TYPE  ZHIRE_STOCK-QUANTITY
*"----------------------------------------------------------------------

  SELECT SINGLE * FROM zhire_stock
    WHERE material = iv_material
    AND plant = iv_plant.

  zhire_stock-material = iv_material.
  zhire_stock-plant = iv_plant.
  zhire_stock-quantity = zhire_stock-quantity + iv_quantity.
  MODIFY zhire_stock.

  PERFORM write_journal USING iv_material iv_quantity.

ENDFUNCTION.
