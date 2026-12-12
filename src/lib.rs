#![no_std]

#[cfg(test)]
#[path = "sendspin/playback.rs"]
mod playback;

#[cfg(test)]
#[path = "timer.rs"]
mod timer;

#[cfg(test)]
#[path = "alarm.rs"]
mod alarm;
