REPORT zhire_return.

PARAMETERS p_contr TYPE zhire_contract-contract OBLIGATORY.
PARAMETERS p_plant TYPE zhire_contract-plant OBLIGATORY.
PARAMETERS p_mode TYPE c LENGTH 1 DEFAULT 'F'.
PARAMETERS p_stat AS CHECKBOX.

START-OF-SELECTION.
  PERFORM run.

FORM run.

  DATA lo_return TYPE REF TO zcl_hire_return.
  DATA lo_statistics TYPE REF TO zcl_hire_statistics.

  CREATE OBJECT lo_return
    EXPORTING
      iv_plant = p_plant.

  TRY.
      lo_return->process( iv_contract = p_contr
                          iv_mode     = p_mode ).
    CATCH zcx_hire.
      MESSAGE 'Return not possible' TYPE 'E'.
  ENDTRY.

  IF p_stat = abap_true.
    CREATE OBJECT lo_statistics.
    lo_statistics->rebuild( ).
  ENDIF.

ENDFORM.
