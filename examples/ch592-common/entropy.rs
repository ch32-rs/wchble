use ch5xx_hal as hal;
use wchble::hci::SoftRunner;
use wchble_trouble::rng;

/// Seed the controller DRBG from ADC temperature noise and give the Host a
/// second stream drawn from it. Refuses a stuck converter.
#[inline(never)]
pub(crate) fn seed_entropy(
    adc_peri: hal::Peri<'_, hal::peripherals::ADC>,
    soft: &mut SoftRunner,
) -> bool {
    use wchble::rand::EntropyPool;
    let mut pool = EntropyPool::new();
    let mut adc = hal::adc::Adc::new(adc_peri, hal::adc::Config::default());
    let mut temperature = adc.enable_temperature();
    let mut values = [0u32; 32];
    let mut distinct = 0usize;
    let mut count = 0u32;
    let mut min = u32::MAX;
    let mut max = 0u32;
    for _ in 0..128 {
        if let Ok(value) = adc.blocking_read(&mut temperature) {
            let value = u32::from(value);
            pool.add_sample(value);
            pool.add_sample(hal::pac::SYSTICK.cntl().read().cntl());
            count += 1;
            min = min.min(value);
            max = max.max(value);
            if !values[..distinct].contains(&value) && distinct < values.len() {
                values[distinct] = value;
                distinct += 1;
            }
        }
    }
    let entropy_ok = count >= 64 && max.wrapping_sub(min) >= 2 && distinct >= 4;
    if !entropy_ok {
        return false;
    }
    let seed = pool.seed();
    let _ = soft.set_entropy_seed(&seed);
    // Advance the controller stream, then seed the Host from fresh output.
    let mut host_seed = [0u8; 32];
    soft.fill_random(&mut host_seed);
    rng::seed(&host_seed);
    soft.entropy_seeded() && rng::seeded()
}
