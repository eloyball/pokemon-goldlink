// Mr. Pokémon's Mystery Egg under the room's random rules (v0.7.4; the v0.7.3 play test:
// everyone got Togepi on Fully random). src/field/script_commands.c ScrCmd_GiveTogepiEgg gives
// the randomizer's pick; the game still has to know the Pokémon that hatches from it.
//
// pret MonIsFromTogepiEgg (sub_0206D8D0 before pret 247f27239, ccd src/field_misc_events.c) first
// requires Togepi, Togetic or Togekiss, then the player's trainer ID, gender, language, game and
// Mr. Pokémon as the egg's met location: those identify the egg on their own. Without the
// species test the hatch sets FLAG_SYS_HATCHED_TOGEPI_EGG and Elm's call for any species, and
// Elm's lab sees it as Togepi (src/individual/coop_walk_out.c, GetPartyMonSpecies there).
// Its first species test (cmp r1, #0xAF; beq) becomes a branch past all three.
COOP_TOGEPI_TEST equ 0x0206D8F6

.nds
.if readu16("base/arm9.bin", COOP_TOGEPI_TEST - 0x02000000) != 0x29AF || (readu16("base/arm9.bin", COOP_TOGEPI_TEST + 2 - 0x02000000) != 0xD008 && readu16("base/arm9.bin", COOP_TOGEPI_TEST + 2 - 0x02000000) != 0xE008)
    .error "coop_mystery_egg.s: base/arm9.bin 0x0206D8F6 is not MonIsFromTogepiEgg's species test"
.endif
.open "base/arm9.bin", 0x02000000
.org COOP_TOGEPI_TEST + 2
.thumb
    b 0x0206D90C // was beq: the trainer checks follow
.close
