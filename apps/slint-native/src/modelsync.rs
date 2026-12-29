// SPDX-License-Identifier: AGPL-3.0-only
//! Window models changed in place (RC2 issue 11). A Slint property holding a
//! model compares by the model, not its rows: a new `ModelRc` on every
//! progress event makes every repeater under it build its items again, four
//! times a second, although most rows are what they were. [`sync`] puts the
//! rows into the model the property already holds and sets only the rows
//! that changed.

use slint::{Model, ModelRc, VecModel};

/// The positions where `new` differs from `old`, for lists of one length.
pub fn changed_rows<T: PartialEq>(old: &[T], new: &[T]) -> Vec<usize> {
    old.iter().zip(new).enumerate().filter(|(_, (a, b))| a != b).map(|(i, _)| i).collect()
}

/// Puts `rows` into `current`, the model a window property holds now: in
/// place when it is a `VecModel` (only the rows that changed are set; a list
/// of another length is replaced inside the same model), else `Some` new
/// model for the caller to set on the property.
pub fn sync<T: Clone + PartialEq + 'static>(current: &ModelRc<T>, rows: Vec<T>) -> Option<ModelRc<T>> {
    let Some(m) = current.as_any().downcast_ref::<VecModel<T>>() else {
        return Some(ModelRc::new(VecModel::from(rows)));
    };
    if m.row_count() != rows.len() {
        m.set_vec(rows);
        return None;
    }
    let old: Vec<T> = m.iter().collect();
    for i in changed_rows(&old, &rows) {
        m.set_row_data(i, rows[i].clone());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changed_rows_are_set_and_the_model_is_kept() {
        assert_eq!(changed_rows(&[1, 2, 3], &[1, 5, 3]), vec![1]);
        assert!(changed_rows(&["a", "b"], &["a", "b"]).is_empty());
        // no model yet (the property's default): one is made
        let fresh = sync(&ModelRc::<i32>::default(), vec![1, 2]).expect("a new model");
        assert_eq!(fresh.iter().collect::<Vec<_>>(), vec![1, 2]);
        // the same model is filled in place, whatever the length
        assert!(sync(&fresh, vec![1, 7]).is_none());
        assert_eq!(fresh.iter().collect::<Vec<_>>(), vec![1, 7]);
        assert!(sync(&fresh, vec![4, 5, 6]).is_none());
        assert_eq!(fresh.iter().collect::<Vec<_>>(), vec![4, 5, 6]);
        assert!(sync(&fresh, vec![]).is_none());
        assert_eq!(fresh.row_count(), 0);
    }
}
