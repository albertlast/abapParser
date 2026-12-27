CLASS zcl_hire_statistics DEFINITION
  PUBLIC
  CREATE PUBLIC.

  PUBLIC SECTION.
    METHODS rebuild.

  PROTECTED SECTION.
  PRIVATE SECTION.
ENDCLASS.



CLASS zcl_hire_statistics IMPLEMENTATION.


  METHOD rebuild.

    DATA lt_stat TYPE STANDARD TABLE OF zhire_stat WITH DEFAULT KEY.

    SELECT plant COUNT( * ) FROM zhire_arch INTO TABLE lt_stat
      GROUP BY plant.

    DELETE FROM zhire_stat.
    INSERT zhire_stat FROM TABLE lt_stat.

  ENDMETHOD.
ENDCLASS.
