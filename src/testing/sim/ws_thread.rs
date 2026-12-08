// Copyright The Glide Authors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Glide's window server actor, on a thread of its own as in Glide.
//!
//! Only one thread runs at a time. The simulator hands control to the actor's
//! thread and waits until the actor finishes an event or queries macOS's window
//! server. Each query yields control back to the simulator so other processes
//! can run between consecutive queries.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};

use crate::actor::window_server::{
    self, MockWindowServer, SkylightSender, WindowServer, install_mock_window_server,
};
use crate::actor::{space_manager, wm_controller};
use crate::sys::screen::SpaceId;
use crate::sys::window_server::{WindowServerId, WindowServerInfo};

/// A query from Glide's window server actor to macOS's window server.
#[derive(Debug)]
pub enum Call {
    ScreenSpaces,
    WindowsForSpaces(Vec<SpaceId>),
    Window(WindowServerId),
}

/// The simulator's reply to a [`Call`].
pub enum Reply {
    ScreenSpaces(Vec<Option<SpaceId>>),
    WindowsForSpaces(Vec<WindowServerInfo>),
    Window(Option<WindowServerInfo>),
}

/// What the window server actor's thread did with control.
#[derive(Debug)]
pub enum Event {
    /// It made a query and is waiting for the reply.
    Call(Call),
    /// It finished handling the event.
    Done,
}

enum ToActor {
    Event(window_server::Event),
    Reply(Reply),
}

enum FromActor {
    Event(Event),
    Panicked(Box<dyn Any + Send>),
}

/// The simulator's end of the window server actor's thread.
pub struct WsThread {
    to: Option<Sender<ToActor>>,
    from: Receiver<FromActor>,
    handle: Option<JoinHandle<()>>,
}

impl WsThread {
    /// Start the window server actor's thread. It waits until given an event.
    pub fn spawn(
        sm_tx: space_manager::Sender,
        wm_tx: wm_controller::Sender,
        skylight_tx: SkylightSender,
    ) -> WsThread {
        let (to, to_rx) = channel();
        let (from_tx, from) = channel();
        let handle = thread::Builder::new()
            .name("window_server".into())
            .spawn(move || {
                let link = Rc::new(Link {
                    to_sim: from_tx.clone(),
                    from_sim: to_rx,
                });
                let run = AssertUnwindSafe(|| actor_main(sm_tx, wm_tx, skylight_tx, link));
                if let Err(panic) = catch_unwind(run)
                    && !panic.is::<Shutdown>()
                {
                    _ = from_tx.send(FromActor::Panicked(panic));
                }
            })
            .unwrap();
        WsThread {
            to: Some(to),
            from,
            handle: Some(handle),
        }
    }

    /// Hand `event` to the actor. Return once it finishes or makes a query.
    pub fn handle(&self, event: window_server::Event) -> Event {
        self.send(ToActor::Event(event))
    }

    /// Give the actor the reply to the query it is waiting on. Return once it
    /// finishes or makes another query.
    pub fn reply(&self, reply: Reply) -> Event {
        self.send(ToActor::Reply(reply))
    }

    fn send(&self, message: ToActor) -> Event {
        let sent = self.to.as_ref().unwrap().send(message);
        match (sent, self.from.recv()) {
            (_, Ok(FromActor::Event(event))) => event,
            (_, Ok(FromActor::Panicked(panic))) => resume_unwind(panic),
            (_, Err(_)) => panic!("the window server actor's thread exited"),
        }
    }
}

impl Drop for WsThread {
    fn drop(&mut self) {
        // The thread unwinds out of whatever it is waiting on and exits.
        drop(self.to.take());
        if let Some(handle) = self.handle.take() {
            _ = handle.join();
        }
    }
}

/// Unwinds the window server actor's thread once the simulator is gone.
struct Shutdown;

fn shutdown() -> ! {
    resume_unwind(Box::new(Shutdown))
}

fn actor_main(
    sm_tx: space_manager::Sender,
    wm_tx: wm_controller::Sender,
    skylight_tx: SkylightSender,
    link: Rc<Link>,
) {
    let _guard = install_mock_window_server(Rc::clone(&link) as Rc<dyn MockWindowServer>);
    let mut ws = WindowServer::new(sm_tx, wm_tx, skylight_tx);
    loop {
        match link.recv() {
            ToActor::Event(event) => {
                ws.on_event(event);
                link.send(Event::Done);
            }
            ToActor::Reply(_) => panic!("a reply came for no window server query"),
        }
    }
}

struct Link {
    to_sim: Sender<FromActor>,
    from_sim: Receiver<ToActor>,
}

impl Link {
    fn send(&self, event: Event) {
        if self.to_sim.send(FromActor::Event(event)).is_err() {
            shutdown();
        }
    }

    fn recv(&self) -> ToActor {
        self.from_sim.recv().unwrap_or_else(|_| shutdown())
    }

    fn call(&self, call: Call) -> Reply {
        self.send(Event::Call(call));
        match self.recv() {
            ToActor::Reply(reply) => reply,
            ToActor::Event(_) => panic!("window server actor received an event mid-query"),
        }
    }
}

impl MockWindowServer for Link {
    fn screen_spaces(&self) -> Vec<Option<SpaceId>> {
        match self.call(Call::ScreenSpaces) {
            Reply::ScreenSpaces(spaces) => spaces,
            _ => unreachable!(),
        }
    }

    fn windows_for_spaces(&self, spaces: &[SpaceId]) -> Vec<WindowServerInfo> {
        match self.call(Call::WindowsForSpaces(spaces.to_vec())) {
            Reply::WindowsForSpaces(windows) => windows,
            _ => unreachable!(),
        }
    }

    fn window(&self, wsid: WindowServerId) -> Option<WindowServerInfo> {
        match self.call(Call::Window(wsid)) {
            Reply::Window(info) => info,
            _ => unreachable!(),
        }
    }
}
