//! Step 5b: a branch and its slot.
use super::*;

lanes!(
    #[ignore = "#1087 step 5b: an interrupt never lands on a slot"]
    s5b_an_interrupt_on_a_slot_names_the_branch_dynamic,
    s5b_an_interrupt_on_a_slot_names_the_branch_native,
    sweep(
        program!(XBRANCH, xbranch, xbranch_sparse, xbranch_fixed),
        Source::Pi,
        WHOLE
    )
);
lanes!(
    #[ignore = "#1087 step 5b: an interrupt never lands on a slot"]
    s5b_compare_on_a_slot_names_the_branch_dynamic,
    s5b_compare_on_a_slot_names_the_branch_native,
    sweep(
        program!(XBRANCH, xbranch, xbranch_sparse, xbranch_fixed),
        Source::Compare,
        WHOLE
    )
);
lanes!(
    #[ignore = "#1087 step 5b: an interrupt never lands on a slot"]
    s5b_an_interrupt_on_a_jal_slot_keeps_the_link_dynamic,
    s5b_an_interrupt_on_a_jal_slot_keeps_the_link_native,
    sweep(
        program!(XJAL, xjal, xjal_sparse, xjal_fixed),
        Source::Pi,
        WHOLE
    )
);
lanes!(
    #[ignore = "#1087 step 5b: an interrupt waits for the end of the slice"]
    s5b_an_interrupt_at_an_annulled_slot_waits_one_word_dynamic,
    s5b_an_interrupt_at_an_annulled_slot_waits_one_word_native,
    sweep(
        program!(XANNUL, xannul, xannul_sparse, xannul_fixed),
        Source::Pi,
        WHOLE
    )
);
