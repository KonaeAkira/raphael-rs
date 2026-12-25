use super::*;
use crate::{actions::ActionCombo, tropical::tests::settings};
use raphael_sim::{Action, SimulationState};

fn label(cp: u16, least_slow: u8, duration: u16) -> Label {
    Label {
        state: SimulationState {
            cp,
            ..SimulationState::new(&settings(&[]).simulator_settings)
        },
        duration,
        least_slow,
        parent: 0,
        action: Some(ActionCombo::Single(Action::BasicTouch)),
    }
}

/// The CP of the labels of depth 1 that a new pass expands, if it reaches them with `labels`.
fn pass(deferred: &mut Deferred, most_slow: u8, labels: &[Label]) -> Vec<u16> {
    let mut pending = Pending::new();
    pending.advance();
    labels.iter().for_each(|&x| pending.push(x).unwrap());
    let layer = deferred.advance(most_slow, &mut pending).unwrap();
    let labels = layer.into_groups().concat();
    labels.iter().map(|x| x.state.cp).collect()
}

#[test]
fn a_higher_limit_admits_each_label_once() {
    let mut deferred = Deferred::default();
    let labels = [label(50, 4, 2), label(60, 5, 3)];
    assert_eq!(pass(&mut deferred, 3, &labels), []);
    assert_eq!(deferred.next_limit(None), Some(4));
    assert_eq!(pass(&mut deferred, 4, &[]), [50]);
    assert_eq!(deferred.next_limit(None), Some(5));
    assert_eq!(pass(&mut deferred, 5, &[]), [60]);
    assert_eq!(deferred.next_limit(None), None);
}

#[test]
fn a_label_removes_the_worse_ones_that_wait() {
    let mut deferred = Deferred::default();
    assert_eq!(pass(&mut deferred, 3, &[label(50, 5, 3)]), []);
    assert_eq!(pass(&mut deferred, 4, &[label(50, 4, 2)]), [50]);
    assert_eq!(deferred.next_limit(None), None);
}

#[test]
fn only_a_slower_label_cannot_improve_the_best_macro() {
    let mut deferred = Deferred::default();
    pass(&mut deferred, 3, &[label(50, 5, 2)]);
    assert_eq!(deferred.next_limit(Some(label(0, 5, 20))), Some(5));
    assert_eq!(deferred.next_limit(Some(label(0, 4, 20))), None);
}
