//! What it takes to see that an object's steps are one movement, and to draw
//! that movement: the paths a stream states ([`path`]), the movements in them
//! that the payload's grid broke up ([`movement`]), and the path of least
//! acceleration by a stated one ([`solver`]).
//!
//! Nothing uses them yet: what draws the objects' paths while they are played
//! comes in the next change.
#![allow(dead_code)]

mod movement;
mod path;
mod solver;
