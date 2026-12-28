//! Asset bytes embedded in the executable with `include_bytes!`, so the game
//! works no matter which folder the .exe is started from.

use crate::theme::{Sound, Toy};

/// The binary glTF (.glb) file of a toy.
pub fn model_glb(toy: Toy) -> &'static [u8] {
    match toy {
        Toy::Bunny => include_bytes!("../assets/models/cute_bunny.glb"),
        Toy::Butterfly => include_bytes!("../assets/models/butterfly.glb"),
        Toy::Kitty => include_bytes!("../assets/models/cute_kitty.glb"),
        Toy::Unicorn => include_bytes!("../assets/models/toy_unicorn.glb"),
        Toy::Duckling => include_bytes!("../assets/models/rubber_duckling.glb"),
        Toy::Puppy => include_bytes!("../assets/models/cute_puppy.glb"),
        Toy::Crown => include_bytes!("../assets/models/royal_crown.glb"),
        Toy::Heart => include_bytes!("../assets/models/sparkle_heart.glb"),
        Toy::Rocket => include_bytes!("../assets/models/toy_rocket.glb"),
        Toy::Dino => include_bytes!("../assets/models/cute_dino.glb"),
        Toy::Elephant => include_bytes!("../assets/models/baby_elephant.glb"),
        Toy::Train => include_bytes!("../assets/models/toy_train.glb"),
        Toy::Lion => include_bytes!("../assets/models/toy_lion.glb"),
        Toy::Planet => include_bytes!("../assets/models/ringed_planet.glb"),
        Toy::Star => include_bytes!("../assets/models/turbo_star.glb"),
        Toy::Robot => include_bytes!("../assets/models/toy_robot.glb"),
    }
}

/// The WAV file of a sound clip.
pub fn sound_wav(sound: Sound) -> &'static [u8] {
    match sound {
        Sound::BunnyBoing => include_bytes!("../assets/sounds/bunny_boing.wav"),
        Sound::DinoChirp => include_bytes!("../assets/sounds/dino_chirp.wav"),
        Sound::DuckQuack => include_bytes!("../assets/sounds/duck_quack.wav"),
        Sound::ElephantTrumpet => include_bytes!("../assets/sounds/elephant_trumpet.wav"),
        Sound::FairyChime => include_bytes!("../assets/sounds/fairy_chime.wav"),
        Sound::KittyMeow => include_bytes!("../assets/sounds/kitty_meow.wav"),
        Sound::LionRoar => include_bytes!("../assets/sounds/lion_roar.wav"),
        Sound::PuppyWoof => include_bytes!("../assets/sounds/puppy_woof.wav"),
        Sound::RobotBoop => include_bytes!("../assets/sounds/robot_boop.wav"),
        Sound::RocketWhoosh => include_bytes!("../assets/sounds/rocket_whoosh.wav"),
        Sound::TrainChooChoo => include_bytes!("../assets/sounds/train_choochoo.wav"),
        Sound::UnicornSparkle => include_bytes!("../assets/sounds/unicorn_sparkle.wav"),
    }
}
