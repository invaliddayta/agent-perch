//! A tiny single-threaded "shared promise": many awaiters, one result. Used where the TS code
//! shares a Promise (a mic stop joined by a Send, an upload, a timer).

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

struct Inner<T> {
    value: Option<T>,
    wakers: Vec<Waker>,
}

pub struct Signal<T: Clone>(Rc<RefCell<Inner<T>>>);

impl<T: Clone> Clone for Signal<T> {
    fn clone(&self) -> Self {
        Signal(self.0.clone())
    }
}

impl<T: Clone> Default for Signal<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Clone> Signal<T> {
    pub fn new() -> Self {
        Signal(Rc::new(RefCell::new(Inner {
            value: None,
            wakers: Vec::new(),
        })))
    }
    /// Settles once; later calls are ignored (like resolving a settled Promise).
    pub fn set(&self, v: T) {
        let wakers = {
            let mut i = self.0.borrow_mut();
            if i.value.is_some() {
                return;
            }
            i.value = Some(v);
            std::mem::take(&mut i.wakers)
        };
        for w in wakers {
            w.wake();
        }
    }
}

impl<T: Clone> Future for Signal<T> {
    type Output = T;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let mut i = self.0.borrow_mut();
        match &i.value {
            Some(v) => Poll::Ready(v.clone()),
            None => {
                if !i.wakers.iter().any(|w| w.will_wake(cx.waker())) {
                    i.wakers.push(cx.waker().clone());
                }
                Poll::Pending
            }
        }
    }
}

/// A boxed local future.
pub type LocalFuture<T> = Pin<Box<dyn Future<Output = T>>>;
