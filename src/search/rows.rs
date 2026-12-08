use std::{
    ops::{Index, Range},
    sync::{Arc, Weak},
};

use rayon::iter::Either;

use crate::browser::Entry;

#[derive(Clone, Copy)]
pub(super) struct RowLocation {
    pub(super) listing: u32,
    pub(super) offset: u32,
}

#[derive(Default)]
pub(super) struct OrderedRows {
    listings: Box<[Arc<[Entry]>]>,
    positions: Box<[RowLocation]>,
}

impl OrderedRows {
    pub(super) fn new(listings: Vec<Arc<[Entry]>>, positions: Vec<RowLocation>) -> Self {
        Self {
            listings: listings.into_boxed_slice(),
            positions: positions.into_boxed_slice(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.positions.len()
    }

    pub(super) fn get(&self, row: usize) -> Option<&Entry> {
        self.positions
            .get(row)
            .map(|location| &self.listings[location.listing as usize][location.offset as usize])
    }

    pub(super) fn iter(&self) -> impl ExactSizeIterator<Item = &Entry> + DoubleEndedIterator {
        self.iter_positions(&self.positions)
    }

    pub(super) fn range(
        &self,
        range: Range<usize>,
    ) -> Option<impl ExactSizeIterator<Item = &Entry> + DoubleEndedIterator> {
        Some(self.iter_positions(self.positions.get(range)?))
    }

    fn iter_positions<'a>(
        &'a self,
        positions: &'a [RowLocation],
    ) -> impl ExactSizeIterator<Item = &'a Entry> + DoubleEndedIterator {
        positions
            .iter()
            .map(|location| &self.listings[location.listing as usize][location.offset as usize])
    }
}

impl Index<usize> for OrderedRows {
    type Output = Entry;

    fn index(&self, row: usize) -> &Self::Output {
        self.get(row).expect("ordered search row out of range")
    }
}

#[derive(Clone)]
pub(super) enum Rows {
    Listing(Arc<[Entry]>),
    Tree(Arc<OrderedRows>),
}

impl Rows {
    pub(super) fn view(&self) -> RowView<'_> {
        match self {
            Self::Listing(rows) => RowView::Listing(rows),
            Self::Tree(rows) => RowView::Tree(rows),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.view().len()
    }

    pub(super) fn iter(&self) -> impl ExactSizeIterator<Item = &Entry> + DoubleEndedIterator {
        match self {
            Self::Listing(rows) => Either::Left(rows.iter()),
            Self::Tree(rows) => Either::Right(rows.iter()),
        }
    }

    pub(super) fn range(
        &self,
        range: Range<usize>,
    ) -> Option<impl ExactSizeIterator<Item = &Entry> + DoubleEndedIterator> {
        Some(match self {
            Self::Listing(rows) => Either::Left(rows.get(range)?.iter()),
            Self::Tree(rows) => Either::Right(rows.range(range)?),
        })
    }

    pub(super) fn downgrade(&self) -> WeakRows {
        match self {
            Self::Listing(rows) => WeakRows::Listing(Arc::downgrade(rows)),
            Self::Tree(rows) => WeakRows::Tree(Arc::downgrade(rows)),
        }
    }
}

#[derive(Clone)]
pub(super) enum WeakRows {
    Listing(Weak<[Entry]>),
    Tree(Weak<OrderedRows>),
}

impl WeakRows {
    pub(super) fn upgrade(&self) -> Option<Rows> {
        match self {
            Self::Listing(rows) => rows.upgrade().map(Rows::Listing),
            Self::Tree(rows) => rows.upgrade().map(Rows::Tree),
        }
    }

    pub(super) fn strong_count(&self) -> usize {
        match self {
            Self::Listing(rows) => rows.strong_count(),
            Self::Tree(rows) => rows.strong_count(),
        }
    }

    pub(super) fn ptr_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Listing(rows), Self::Listing(other)) => Weak::ptr_eq(rows, other),
            (Self::Tree(rows), Self::Tree(other)) => Weak::ptr_eq(rows, other),
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum RowView<'a> {
    Listing(&'a [Entry]),
    Tree(&'a OrderedRows),
}

impl<'a> RowView<'a> {
    pub(super) fn len(self) -> usize {
        match self {
            Self::Listing(rows) => rows.len(),
            Self::Tree(rows) => rows.len(),
        }
    }

    pub(super) fn get(self, row: usize) -> Option<&'a Entry> {
        match self {
            Self::Listing(rows) => rows.get(row),
            Self::Tree(rows) => rows.get(row),
        }
    }
}
