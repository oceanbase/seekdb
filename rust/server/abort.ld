/* Augment LLD's default layout only for the aborting Linux server. */
SECTIONS {
  /DISCARD/ : { *(.eh_frame) }
}
INSERT AFTER .text;
