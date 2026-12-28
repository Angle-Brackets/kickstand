// SPDX-License-Identifier: GPL-3.0-only
//! Power, temperature and clock readings, all read-only. Command ids and layouts from libnx `i2c.c`, `psm.c`,
//! `ts.c` and `clkrst.c` (ISC); the fuel gauge's registers and scales from its data sheet and hekate's
//! `max17050.c` (facts only).

use nx::ipc::sf::{self, sm};
use nx::result::Result;
use nx::service;

macro_rules! plain_service {
    ($service:ident, $client:ident, $name:literal) => {
        nx::ipc_client_define_client_default!($service);
        impl $client for $service {}

        impl service::IService for $service {
            fn get_name() -> sm::ServiceName {
                sm::ServiceName::new($name)
            }

            fn as_domain() -> bool {
                false
            }

            fn post_initialize(&mut self) -> Result<()> {
                Ok(())
            }
        }
    };
}

#[nx_derive::ipc_trait]
#[default_client]
pub trait I2cSession {
    /// `i2csessionExecuteCommandList`.
    #[ipc_rid(12)]
    fn execute_command_list(&self, out: sf::OutAutoSelectBuffer<u8>, commands: sf::InPointerBuffer<u8>);
}

#[nx_derive::ipc_trait]
pub trait I2cManager {
    /// `i2cOpenSession`.
    #[ipc_rid(1)]
    #[return_session]
    fn open_session(&self, device: u32) -> I2cSession;
}
plain_service!(I2cService, II2cManagerClient, "i2c");

/// `I2cDevice_Max17050`.
const DEVICE_MAX17050: u32 = 10;

const REG_REP_CAP: u8 = 0x05;
const REG_REP_SOC: u8 = 0x06;
const REG_VCELL: u8 = 0x09;
const REG_CURRENT: u8 = 0x0A;
const REG_AVG_CURRENT: u8 = 0x0B;

/// The battery's fuel gauge.
pub struct FuelGauge(I2cSession);

pub struct Battery {
    /// Negative while discharging.
    pub current_ua: i32,
    pub avg_current_ua: i32,
    pub voltage_uv: u32,
    /// 1/256 of a percent.
    pub charge_256ths: u16,
    pub remaining_uah: u32,
}

impl FuelGauge {
    pub fn open() -> Result<Self> {
        service::new_service_object::<I2cService>()?.open_session(DEVICE_MAX17050).map(FuelGauge)
    }

    /// Reads a register: send its number (start condition), then receive two bytes (start and stop).
    fn register(&self, reg: u8) -> Result<u16> {
        const START: u8 = 1 << 6;
        const START_STOP: u8 = 3 << 6;
        const RECEIVE: u8 = 1;
        let commands = [START, 1, reg, RECEIVE | START_STOP, 2];
        let mut out = [0u8; 2];
        self.0.execute_command_list(sf::Buffer::from_mut_array(&mut out), sf::Buffer::from_array(&commands))?;
        Ok(u16::from_le_bytes(out))
    }

    pub fn read(&self) -> Result<Battery> {
        // 1.5625 uV a step over the 5 mOhm sense resistor, at the board's gain of 1.99993: 156.255 uA.
        let current = |raw: u16| (i64::from(raw as i16) * 156_255 / 1000) as i32;
        Ok(Battery {
            current_ua: current(self.register(REG_CURRENT)?),
            avg_current_ua: current(self.register(REG_AVG_CURRENT)?),
            // 0.625 mV a step, in the upper 13 bits.
            voltage_uv: u32::from(self.register(REG_VCELL)? >> 3) * 625,
            charge_256ths: self.register(REG_REP_SOC)?,
            // 5 uVh a step over 5 mOhm, at a gain of 2: 0.5 mAh.
            remaining_uah: u32::from(self.register(REG_REP_CAP)?) * 500,
        })
    }
}

#[nx_derive::ipc_trait]
pub trait PowerStateManager {
    /// `psmGetChargerType`: 0 when none is connected.
    #[ipc_rid(1)]
    fn get_charger_type(&self) -> u32;
}
plain_service!(PsmService, IPowerStateManagerClient, "psm");

pub struct Charger(PsmService);

impl Charger {
    pub fn open() -> Result<Self> {
        service::new_service_object::<PsmService>().map(Charger)
    }

    pub fn connected(&self) -> Result<bool> {
        Ok(self.0.get_charger_type()? != 0)
    }
}

#[nx_derive::ipc_trait]
#[default_client]
pub trait TemperatureSession {
    /// `tsSessionGetTemperature` (10.0+): degrees Celsius, as the bits of an `f32`.
    #[ipc_rid(4)]
    fn get_temperature(&self) -> u32;
}

#[nx_derive::ipc_trait]
pub trait TemperatureManager {
    /// `tsOpenSession` (8.0+).
    #[ipc_rid(4)]
    #[return_session]
    fn open_session(&self, device_code: u32) -> TemperatureSession;
}
plain_service!(TsService, ITemperatureManagerClient, "ts");

/// `TsDeviceCode_LocationInternal`: the board.
pub const SENSOR_PCB: u32 = 0x4100_0001;
/// `TsDeviceCode_LocationExternal`: the processor.
pub const SENSOR_SOC: u32 = 0x4100_0002;

pub struct Thermometer(TemperatureSession);

impl Thermometer {
    pub fn open(sensor: u32) -> Result<Self> {
        service::new_service_object::<TsService>()?.open_session(sensor).map(Thermometer)
    }

    /// Thousandths of a degree Celsius.
    pub fn read(&self) -> Result<i32> {
        Ok((f32::from_bits(self.0.get_temperature()?) * 1000.0) as i32)
    }
}

#[derive(nx_derive::Request, nx_derive::Response, Copy, Clone, Default)]
#[repr(C)]
pub struct OpenClockArgs {
    pub module: u32,
    pub unk: u32,
}

#[nx_derive::ipc_trait]
#[default_client]
pub trait ClockSession {
    /// `clkrstGetClockRate`, in Hz.
    #[ipc_rid(8)]
    fn get_clock_rate(&self) -> u32;
}

#[nx_derive::ipc_trait]
pub trait ClockManager {
    /// `clkrstOpenSession` (8.0+).
    #[ipc_rid(0)]
    #[return_session]
    fn open_session(&self, args: OpenClockArgs) -> ClockSession;
}
plain_service!(ClkrstService, IClockManagerClient, "clkrst");

/// `PcvModuleId_CpuBus`, `_GPU` and `_EMC` (memory).
pub const CLOCKS: [u32; 3] = [0x4000_0001, 0x4000_0002, 0x4000_0039];

pub struct Clock(ClockSession);

impl Clock {
    pub fn open(module: u32) -> Result<Self> {
        service::new_service_object::<ClkrstService>()?.open_session(OpenClockArgs { module, unk: 3 }).map(Clock)
    }

    pub fn khz(&self) -> Result<u32> {
        Ok(self.0.get_clock_rate()? / 1000)
    }
}
