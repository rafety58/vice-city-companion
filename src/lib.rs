use std::{
    ffi::{c_char, c_void},
    fs,
    path::PathBuf,
    slice, str,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
};

use pengvin_mod::actions::{ActionId, KeyChord, PadChord};
use pengvin_mod::input::{
    MOD_CTRL, MOD_SHIFT, PAD_A, PAD_B, PAD_LEFT_SHOULDER, PAD_LEFT_THUMB, Pad, VK_F6,
};
use pengvin_mod::overlay::Overlay;
use pengvin_mod::{Host, LogLevel, NativeMod, declare_mod};
use vise_bridge::ViseBridgeMod;

const EXPECTED_BUILD: u32 = 1794606036;

// GTA VI build 1.0.2.1 spawn implementation.
const PIN_RVA: usize = 0x0381_A110;
const UNPIN_RVA: usize = 0x0205_D410;

const PED_TASK_TYPE: u64 = 0x50C400F33D4A0D55;
const CREATE_PED_ASYNC: u64 = 0x84FAC91ED5FE7B56;

// German Shepherd (male): preserved as the default model.
const DOG_MODEL: u64 = 0x1CFE14F55D98CE23;

const VISE_FOCUS_EVENT: &str = "vice_city_companion:focus";
const VISE_COMMAND_EVENT: &str = "vice_city_companion:command";
const VISE_EMIT_EVENT_TOPIC: &str = "vise:emit_event";
const FOCUS_EVENT_HEARTBEAT_FRAMES: u32 = 15;

// ABI-compatible prefix of vise_host_api_v1 through unsubscribe_event.
// Function slots are pointer-sized, matching the C API table.
#[repr(C)]
#[allow(dead_code)]
struct ViseHostApiPrefix {
    size: u32,
    abi_major: u16,
    abi_minor: u16,
    ctx: *mut c_void,
    _log: usize,
    _register_tick: usize,
    _unregister_tick: usize,
    _query_capability: usize,
    _register_ui: usize,
    _unregister_ui: usize,
    _invoke_native: usize,
    _invoke_interface: usize,
    _resolve_native_name: usize,
    _is_menu_open: usize,
    _target_image: usize,
    subscribe_event: usize,
    unsubscribe_event: usize,
}

// Verify the prefix offsets against the VISE ABI 1.3 layout.
const _: () = assert!(std::mem::offset_of!(ViseHostApiPrefix, subscribe_event) == 104);
const _: () = assert!(std::mem::size_of::<ViseHostApiPrefix>() == 120);

#[repr(C)]
#[derive(Clone, Copy)]
struct ViseStrView {
    data: *const c_char,
    len: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ViseHandle {
    id: u32,
    generation: u32,
}

#[repr(C)]
struct VisePluginInfoV1 {
    size: u32,
    abi_major: u16,
    abi_minor: u16,
    name: ViseStrView,
    version: ViseStrView,
    author: ViseStrView,
}

type ViseEventFn =
    unsafe extern "C" fn(user: *mut c_void, name: ViseStrView, payload_json: ViseStrView);

type ViseSubscribeEventFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    name: ViseStrView,
    callback: ViseEventFn,
    user: *mut c_void,
    out_handle: *mut ViseHandle,
) -> i32;

type ViseUnsubscribeEventFn = unsafe extern "C" fn(ctx: *mut c_void, handle: ViseHandle) -> i32;

struct ViseSubscription {
    ctx: usize,
    unsubscribe_fn: usize,
    handle: ViseHandle,
}

static COMPANION_INSTANCE: AtomicUsize = AtomicUsize::new(0);
static VISE_SUBSCRIPTION: Mutex<Option<ViseSubscription>> = Mutex::new(None);

// Serializes event callbacks against NativeMod::shutdown.
static VISE_CALLBACK_GUARD: Mutex<()> = Mutex::new(());

fn vise_string_view(value: &'static str) -> ViseStrView {
    ViseStrView {
        data: value.as_ptr().cast::<c_char>(),
        len: value.len(),
    }
}

fn unsubscribe_vise_command_subscription() {
    let subscription = VISE_SUBSCRIPTION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();

    if let Some(subscription) = subscription {
        if subscription.unsubscribe_fn != 0 {
            let unsubscribe: ViseUnsubscribeEventFn =
                unsafe { std::mem::transmute(subscription.unsubscribe_fn) };

            let _ = unsafe { unsubscribe(subscription.ctx as *mut c_void, subscription.handle) };
        }
    }
}

// Called by VISE when the companion is registered as a native plugin.
unsafe extern "C" fn vise_plugin_init(host_ptr: *const c_void, info_ptr: *mut c_void) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        const VISE_OK: i32 = 0;
        const VISE_ERR_INVALID_ARG: i32 = 1;
        const VISE_ERR_ABI_MISMATCH: i32 = 2;
        const VISE_ERR_NOT_SUPPORTED: i32 = 3;
        const VISE_ERR_UNAVAILABLE: i32 = 7;
        const VISE_ERR_ALREADY_REGISTERED: i32 = 4;

        if host_ptr.is_null() || info_ptr.is_null() {
            return VISE_ERR_INVALID_ARG;
        }

        // The metadata views reference static strings and remain valid
        // for the lifetime of the plugin.
        let info = &mut *info_ptr.cast::<VisePluginInfoV1>();

        *info = VisePluginInfoV1 {
            size: std::mem::size_of::<VisePluginInfoV1>() as u32,
            abi_major: 1,
            abi_minor: 3,
            name: vise_string_view("Vice City Companion"),
            version: vise_string_view("0.5.4-dev.4"),
            author: vise_string_view("Katie"),
        };

        let api = &*host_ptr.cast::<ViseHostApiPrefix>();

        if (api.size as usize) < std::mem::size_of::<ViseHostApiPrefix>()
            || api.abi_major != 1
            || api.abi_minor < 3
        {
            return VISE_ERR_ABI_MISMATCH;
        }

        if api.ctx.is_null() || api.subscribe_event == 0 || api.unsubscribe_event == 0 {
            return VISE_ERR_NOT_SUPPORTED;
        }

        let instance = COMPANION_INSTANCE.load(Ordering::Acquire);

        if instance == 0 {
            return VISE_ERR_UNAVAILABLE;
        }

        let subscribe: ViseSubscribeEventFn = std::mem::transmute(api.subscribe_event);

        let mut handle = ViseHandle {
            id: 0,
            generation: 0,
        };

        let status = subscribe(
            api.ctx,
            vise_string_view(VISE_COMMAND_EVENT),
            on_vise_command_event,
            instance as *mut c_void,
            &mut handle,
        );

        if status != VISE_OK {
            return status;
        }

        let mut subscription = VISE_SUBSCRIPTION.lock().unwrap_or_else(|e| e.into_inner());

        if subscription.is_some() {
            let unsubscribe: ViseUnsubscribeEventFn = std::mem::transmute(api.unsubscribe_event);

            let _ = unsubscribe(api.ctx, handle);
            return VISE_ERR_ALREADY_REGISTERED;
        }

        *subscription = Some(ViseSubscription {
            ctx: api.ctx as usize,
            unsubscribe_fn: api.unsubscribe_event,
            handle,
        });

        VISE_OK
    }))
    .unwrap_or(8)
}

// Called by VISE before the plugin session is destroyed.
unsafe extern "C" fn vise_plugin_shutdown(_host_ptr: *const c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _callback_guard = VISE_CALLBACK_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        unsubscribe_vise_command_subscription();
    }));
}

#[derive(Clone, Copy)]
struct DogVariant {
    label: &'static str,
    model_name: &'static str,
}

#[derive(Clone, Copy)]
struct DogBreed {
    name: &'static str,
    first_variant: usize,
    variant_count: usize,
}

// Model names are taken from Kerosene's GTA VI ped catalogue.
// Keep each breed's variants together.
const DOG_VARIANTS: [DogVariant; 46] = [
    DogVariant {
        label: "Female",
        model_name: "crm_dog_boxer_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_boxer_m_00",
    },
    DogVariant {
        label: "Stray Male",
        model_name: "crm_dog_boxerstray_m_00",
    },
    DogVariant {
        label: "Female",
        model_name: "crm_dog_bulldogfrench_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_bulldogfrench_m_00",
    },
    DogVariant {
        label: "Stray Male",
        model_name: "crm_dog_bulldogfrenchstray_m_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_carolina_m_00",
    },
    DogVariant {
        label: "Stray Female",
        model_name: "crm_dog_carolinastray_f_00",
    },
    DogVariant {
        label: "Stray Male",
        model_name: "crm_dog_carolinastray_m_00",
    },
    DogVariant {
        label: "Female",
        model_name: "crm_dog_catahoulacur_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_catahoulacur_m_00",
    },
    DogVariant {
        label: "Stray Male",
        model_name: "crm_dog_catahoulacurstray_m_00",
    },
    DogVariant {
        label: "Female",
        model_name: "crm_dog_chihuahua_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_chihuahua_m_00",
    },
    DogVariant {
        label: "Stray Male",
        model_name: "crm_dog_chihuahuastray_m_00",
    },
    DogVariant {
        label: "Female",
        model_name: "crm_dog_collieborder_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_collieborder_m_00",
    },
    DogVariant {
        label: "Stray Male",
        model_name: "crm_dog_collieborderstray_m_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_dachshund_m_00",
    },
    DogVariant {
        label: "Female",
        model_name: "crm_dog_foxhoundamerican_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_foxhoundamerican_m_00",
    },
    DogVariant {
        label: "Stray Male",
        model_name: "crm_dog_foxhoundamericanstray_m_00",
    },
    DogVariant {
        label: "Female",
        model_name: "crm_dog_malinoisbelgian_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_malinoisbelgian_m_00",
    },
    DogVariant {
        label: "Female",
        model_name: "crm_dog_maltese_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_maltese_m_00",
    },
    DogVariant {
        label: "Female",
        model_name: "crm_dog_pinscherdoberman_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_pinscherdoberman_m_00",
    },
    DogVariant {
        label: "Female",
        model_name: "crm_dog_poodlestandard_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_poodlestandard_m_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_retrieverlabrador_m_00",
    },
    DogVariant {
        label: "Stray Female",
        model_name: "crm_dog_retrieverlabradorstray_f_00",
    },
    DogVariant {
        label: "Stray Male",
        model_name: "crm_dog_retrieverlabradorstray_m_00",
    },
    DogVariant {
        label: "Female",
        model_name: "crm_dog_rottweiler_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_rottweiler_m_00",
    },
    DogVariant {
        label: "Stray Male",
        model_name: "crm_dog_rottweilerstray_m_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_shepherdaustralian_m_00",
    },
    DogVariant {
        label: "Female",
        model_name: "crm_dog_shepherdgerman_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_shepherdgerman_m_00",
    },
    DogVariant {
        label: "Stray Male",
        model_name: "crm_dog_shepherdgermanstray_m_00",
    },
    DogVariant {
        label: "Female",
        model_name: "crm_dog_terrierbullpitamerican_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_terrierbullpitamerican_m_00",
    },
    DogVariant {
        label: "Stray Male",
        model_name: "crm_dog_terrierbullpitamericanstray_m_00",
    },
    DogVariant {
        label: "Female",
        model_name: "crm_dog_terrieryorkshire_f_00",
    },
    DogVariant {
        label: "Male",
        model_name: "crm_dog_terrieryorkshire_m_00",
    },
    DogVariant {
        label: "Stray Male",
        model_name: "crm_dog_terrieryorkshirestray_m_00",
    },
];

const DOG_BREEDS: [DogBreed; 18] = [
    DogBreed {
        name: "Boxer",
        first_variant: 0,
        variant_count: 3,
    },
    DogBreed {
        name: "French Bulldog",
        first_variant: 3,
        variant_count: 3,
    },
    DogBreed {
        name: "Carolina Dog",
        first_variant: 6,
        variant_count: 3,
    },
    DogBreed {
        name: "Catahoula Cur",
        first_variant: 9,
        variant_count: 3,
    },
    DogBreed {
        name: "Chihuahua",
        first_variant: 12,
        variant_count: 3,
    },
    DogBreed {
        name: "Border Collie",
        first_variant: 15,
        variant_count: 3,
    },
    DogBreed {
        name: "Dachshund",
        first_variant: 18,
        variant_count: 1,
    },
    DogBreed {
        name: "American Foxhound",
        first_variant: 19,
        variant_count: 3,
    },
    DogBreed {
        name: "Belgian Malinois",
        first_variant: 22,
        variant_count: 2,
    },
    DogBreed {
        name: "Maltese",
        first_variant: 24,
        variant_count: 2,
    },
    DogBreed {
        name: "Doberman Pinscher",
        first_variant: 26,
        variant_count: 2,
    },
    DogBreed {
        name: "Standard Poodle",
        first_variant: 28,
        variant_count: 2,
    },
    DogBreed {
        name: "Labrador Retriever",
        first_variant: 30,
        variant_count: 3,
    },
    DogBreed {
        name: "Rottweiler",
        first_variant: 33,
        variant_count: 3,
    },
    DogBreed {
        name: "Australian Shepherd",
        first_variant: 36,
        variant_count: 1,
    },
    DogBreed {
        name: "German Shepherd",
        first_variant: 37,
        variant_count: 3,
    },
    DogBreed {
        name: "American Pit Bull Terrier",
        first_variant: 40,
        variant_count: 3,
    },
    DogBreed {
        name: "Yorkshire Terrier",
        first_variant: 43,
        variant_count: 3,
    },
];

const DEFAULT_DOG_MODEL_NAME: &str = "crm_dog_shepherdgerman_m_00";
const BREEDS_PER_PAGE: usize = 5;

fn default_dog_variant() -> usize {
    DOG_VARIANTS
        .iter()
        .position(|variant| variant.model_name == DEFAULT_DOG_MODEL_NAME)
        .unwrap_or(0)
}

fn dog_model_hash(index: usize) -> u64 {
    DOG_VARIANTS
        .get(index)
        .map(|variant| model_key(variant.model_name))
        .unwrap_or(DOG_MODEL)
}

fn dog_variant_display(index: usize) -> String {
    let safe_index = index.min(DOG_VARIANTS.len() - 1);
    let variant = DOG_VARIANTS[safe_index];

    let breed_name = DOG_BREEDS
        .iter()
        .find(|breed| {
            safe_index >= breed.first_variant
                && safe_index < breed.first_variant + breed.variant_count
        })
        .map(|breed| breed.name)
        .unwrap_or("Dog");

    format!("{breed_name} ({})", variant.label)
}

fn breed_page_count() -> usize {
    DOG_BREEDS.len().div_ceil(BREEDS_PER_PAGE)
}

fn pack_page_count(count: usize) -> usize {
    count.div_ceil(PACK_PAGE_SIZE).max(1)
}

// Native hashes.
const PLAYER_PED_ID: u64 = 0x6471F11FF69D8A77;
const GET_ENTITY_COORDS: u64 = 0x6C660BB25792A0F9;
const FREEZE_ENTITY_POSITION: u64 = 0x294E68AB82610485;
const SET_ENTITY_HAS_GRAVITY: u64 = 0x5EF7C058F31248D7;
const GET_ENTITY_HEADING: u64 = 0x91D0AAF83DCF226A;

const REQUEST_MODEL: u64 = 0x9DB903CF05D701C5;
const HAS_MODEL_LOADED: u64 = 0x622A2E49ED7C4747;
const IS_MODEL_A_PED: u64 = 0x292E82253C0F6216;
const SET_MODEL_AS_NO_LONGER_NEEDED: u64 = 0xD742B065B5269106;

const DOES_ENTITY_EXIST: u64 = 0xD1F0E9882BD42914;

// Vehicle attachment natives, GTA VI build 1.0.2.1.
// GTA VI signature: Ped (two slots), BOOL p1 (third slot).
// The native database does not specify p1 semantics; probe both values.
const GET_VEHICLE_PED_IS_USING: u64 = 0xE5D157829F6B52FE;
const GET_LAST_DRIVEN_VEHICLE: u64 = 0x4696A1E656B0C1F5;
const GET_CLOSEST_VEHICLE: u64 = 0xC9BAE7E4AD0BA2FC;
const IS_VEHICLE_STOPPED: u64 = 0x8CECADBE873CCEE5;
const IS_VEHICLE_SEAT_FREE: u64 = 0x355B131B1FAD3E4E;
const ATTACH_ENTITY_TO_ENTITY: u64 = 0x54F86920946442C7;
const DETACH_ENTITY: u64 = 0x4071352C9B321629;
const GET_ENTITY_ATTACHED_TO: u64 = 0x75A99B7EA928EC77;

// Initial root-relative rear-seat placement. These are calibration values.
const RIDE_OFFSET_REAR: f32 = -0.65;
const RIDE_OFFSET_HEIGHT: f32 = 0.40;

// GTA VI deletion natives, corroborated by Kerosene's SDK.
const DELETE_PED: u64 = 0x066C9A3A33F10EBF;
const DELETE_ENTITY: u64 = 0x42E65B68B32C7387;
const SET_ENTITY_AS_MISSION_ENTITY: u64 = 0xF7D1A79123E63D77;

const MAX_COMPANIONS: usize = 10;
const PACK_PAGE_SIZE: usize = 5;

const TASK_FOLLOW_TO_OFFSET_OF_ENTITY: u64 = 0xCA847381CFB51BD1;
const TASK_WANDER_IN_AREA: u64 = 0x5C5F0CEA1FABCB93;
const CLEAR_PED_TASKS: u64 = 0xE9500D321E10C3ED;
const TASK_START_SCENARIO_IN_PLACE_HASH: u64 = 0xEDD6EAB0ADB4ABC9;

// GTA VI animal scenarios confirmed during in-game testing.
const SCENARIO_DOG_REST: u64 = 0x00933216;
const SCENARIO_DOG_SNIFF: u64 = 0x024FD8B5;
const SCENARIO_DOG_SIT: u64 = 0x0D9A4F82;
const SCENARIO_DOG_DIG: u64 = 0x3C377977;

// GTA VI animal mammal scenario hashes extracted from the scenario database.
const ANIMAL_SCENARIOS: [u64; 220] = [
    0x00933216, 0x024FD8B5, 0x02710DA9, 0x03AB9DC5, 0x04072D81, 0x05E2C753, 0x070BFCD4, 0x07DC5361,
    0x0A727263, 0x0BCD0433, 0x0C059789, 0x0C82292F, 0x0D9A4F82, 0x0DF1259C, 0x0E327245, 0x0EBFF0F2,
    0x110A597C, 0x11EB4449, 0x1437F511, 0x172BEE9C, 0x17910DB1, 0x19271C9A, 0x1A8B70DE, 0x1B368D18,
    0x1BCCFCA6, 0x1C9B9B9E, 0x1D26AFBF, 0x1DFC3CA7, 0x1FAA44ED, 0x222A203F, 0x24478CC4, 0x2504B753,
    0x264AD7C2, 0x29207A82, 0x29702DCE, 0x2A609E40, 0x2B584359, 0x2BE81550, 0x2C66EBFA, 0x2E5A705E,
    0x2FAAB808, 0x2FC7B3A6, 0x31264148, 0x32A8C3D3, 0x336E95E0, 0x33B5D53D, 0x33F6C78E, 0x349C915E,
    0x352A1DFA, 0x35CA8515, 0x35F89167, 0x3623AE5B, 0x36B5A197, 0x3888F7C7, 0x38978E4E, 0x3B76631F,
    0x3C377977, 0x3FC26101, 0x3FD30467, 0x3FF2BFC9, 0x40C0B36C, 0x42718DA5, 0x43762019, 0x43F8C851,
    0x4404415D, 0x4538C1E2, 0x4597BC15, 0x46ABFA31, 0x490AAA99, 0x4AA291DF, 0x4AAE52DB, 0x4EF04D90,
    0x4F63A62A, 0x51621AC4, 0x52DB683F, 0x53F3FA89, 0x567094F1, 0x57676730, 0x58EEA26C, 0x59775BEF,
    0x59877A25, 0x5DE98DF3, 0x5EEF2F7D, 0x616F717B, 0x62036A46, 0x627F304E, 0x640F3E2B, 0x64D6EE2C,
    0x656A5E13, 0x662C4B10, 0x66B6280C, 0x66DD65BB, 0x69079A05, 0x6B86F68F, 0x6E3D75FB, 0x6E945FC7,
    0x6FBDA2B4, 0x70AACAD1, 0x71F369AD, 0x72507B7C, 0x73FD1A9E, 0x75468E57, 0x755F562B, 0x758456F4,
    0x7593A4B8, 0x7696704D, 0x76A5D3C5, 0x774C6E3F, 0x784DC106, 0x78AD0D26, 0x7A060172, 0x7A123B28,
    0x7CC23B62, 0x7E32E47F, 0x7E5A2B71, 0x7FADFBAC, 0x80641DE5, 0x80D1E0B4, 0x815FE34C, 0x81C1C43B,
    0x82CADE18, 0x82D83535, 0x83941407, 0x843072CF, 0x84BA8648, 0x850C194E, 0x851A47F5, 0x85A71329,
    0x85BF51A2, 0x8787B2D9, 0x8A4063DB, 0x8ADC158A, 0x8F731BD5, 0x916188A3, 0x930651E8, 0x950A9AE8,
    0x9739EAA7, 0x987EBCC9, 0x9908C819, 0x99498B8C, 0x9A5E2ED2, 0x9BFB9033, 0x9D701B2C, 0x9F077BE2,
    0x9F079545, 0x9F235009, 0xA02CCB58, 0xA2F5D360, 0xA3662B0F, 0xA56D9706, 0xA5B99830, 0xA662FF69,
    0xA920A292, 0xAB029AD6, 0xAB45B2DF, 0xAB49EEF8, 0xAB674E8C, 0xAB8F4079, 0xAD6BD825, 0xAE3AF30B,
    0xB15AF58B, 0xB170EA21, 0xB42ACB9F, 0xB549D551, 0xB78EB90A, 0xB9420E14, 0xB9502980, 0xB9AA3E5B,
    0xBA2B2BDC, 0xBB6FA9F0, 0xBE184D62, 0xBEF8FCA9, 0xC17B51C8, 0xC21902BE, 0xC439A401, 0xC6EE0E5D,
    0xC71C6510, 0xC825B39F, 0xC9866499, 0xCA04CE86, 0xCA72B278, 0xCAAD6061, 0xCAEC680D, 0xCB17A751,
    0xCC49906A, 0xCC6CE596, 0xCC8F0A5A, 0xCCB835D7, 0xCD13CBBF, 0xCDD94C4A, 0xCF2AF8F9, 0xCF81841B,
    0xCFD76E24, 0xD0C04CCB, 0xD17C8D80, 0xD457E32C, 0xD584CBEC, 0xD5D2F964, 0xD7EE9297, 0xD7F0DCB9,
    0xD8764A68, 0xD9232D5A, 0xDD8C9AED, 0xDE983507, 0xDF0CC927, 0xE40A805C, 0xE4532173, 0xE5F0C78F,
    0xE5F2E710, 0xE93C2701, 0xEA5A363D, 0xED26665F, 0xEEAE3FA7, 0xEF34E133, 0xEF81F9FE, 0xF10E408A,
    0xF304FC58, 0xF809C0DB, 0xFCBED1D9, 0xFD854A4E,
];

const IS_PED_USING_SCENARIO_HASH: u64 = 0xA837DD93CB2953EE;
const IS_PED_USING_ANY_SCENARIO: u64 = 0x7F07AEBCA854B5CF;
const IS_PED_ACTIVE_IN_SCENARIO: u64 = 0x7D37D33C55ECA06B;
const PED_HAS_USE_SCENARIO_TASK: u64 = 0x37863328D6A1C331;
const SET_PED_KEEP_TASK: u64 = 0xF043FD1068E2C789;
const GET_PED_RELATIONSHIP_GROUP_HASH: u64 = 0x9D26A0FB82422FB7;
const GET_PED_RELATIONSHIP_GROUP_DEFAULT_HASH: u64 = 0xE84E1C71BD022F0F;
const SET_PED_RELATIONSHIP_GROUP_HASH: u64 = 0x7D62226D37F58B53;
const SET_PED_RELATIONSHIP_GROUP_DEFAULT_HASH: u64 = 0xAE786617524C0DF9;
const SET_BLOCKING_OF_NON_TEMPORARY_EVENTS: u64 = 0x9268240B607556B2;

const MAX_MODEL_FRAMES: u32 = 600;
const MAX_CREATE_FRAMES: u32 = 300;

static PED_TOKEN_CACHE: Mutex<Option<(usize, u32)>> = Mutex::new(None);

type EntityRef = (u64, u64);

enum SpawnPhase {
    Idle,
    LoadingModel {
        started: u32,
        model: u64,
        variant: usize,
    },
    CreatingPed {
        holder: Box<[u64; 4]>,
        started: u32,
        model: u64,
        variant: usize,
    },
}

#[derive(Clone, Copy)]
struct DogCompanion {
    entity: EntityRef,
    variant: usize,
}

#[derive(Clone, Copy)]
struct RideState {
    dog: EntityRef,
    vehicle: EntityRef,
    last_status_log_frame: u32,
}

struct Runtime {
    phase: SpawnPhase,
    dogs: Vec<DogCompanion>,
    ride: Option<RideState>,
}

impl Runtime {
    fn new() -> Self {
        Self {
            phase: SpawnPhase::Idle,
            dogs: Vec::with_capacity(MAX_COMPANIONS),
            ride: None,
        }
    }
}

struct ScenarioProbe {
    issued_frame: u32,
    dog: EntityRef,
    scenario: u64,
    label: String,
}

struct AnimalScenarioScanner {
    active: bool,
    next_index: usize,
    dog: Option<EntityRef>,
    pending: Option<ScenarioProbe>,
}

impl AnimalScenarioScanner {
    fn new() -> Self {
        Self {
            active: false,
            next_index: 0,
            dog: None,
            pending: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WheelView {
    Commands,
    DogMenu,
    Breeds,
    Variants,
    Pack,
}

#[derive(Clone, Copy)]
struct WheelState {
    open: bool,
    cancelled_until_release: bool,
    dx: f32,
    dy: f32,
    selected: Option<u8>,
    view: WheelView,
    page: usize,
    selected_breed: usize,
    back_down: bool,
    confirm_down: bool,
    confirm_pending: bool,
    activation_down: bool,
}

impl WheelState {
    fn new() -> Self {
        Self {
            open: false,
            cancelled_until_release: false,
            dx: 0.0,
            dy: 0.0,
            selected: None,
            view: WheelView::Commands,
            page: 0,
            selected_breed: 0,
            back_down: false,
            confirm_down: false,
            confirm_pending: false,
            activation_down: false,
        }
    }
}

#[derive(Clone, Copy)]
struct FocusInteractionMenuState {
    // Companion currently selected by the proximity-focus system.
    target: Option<EntityRef>,
    // Companion captured when its Command Companion list was opened.
    menu_target: Option<EntityRef>,
    ride_active: bool,
    ride_menu_blocked: bool,
    last_sent_frame: u32,
}

impl FocusInteractionMenuState {
    fn new() -> Self {
        Self {
            target: None,
            menu_target: None,
            ride_active: false,
            ride_menu_blocked: false,
            last_sent_frame: 0,
        }
    }
}

// Individual Command Companion actions; unlike the radial/keyboard flags,
// these requests apply to one explicitly selected companion.
#[derive(Clone, Copy)]
enum TargetedCommand {
    Follow,
    Stay,
    Sit,
    LieDown,
    Sniff,
    Dig,
    Ride,
}

#[derive(Clone, Copy)]
struct PendingTargetedCommand {
    entity: EntityRef,
    command: TargetedCommand,
}

fn wheel_option_count(wheel: &WheelState) -> usize {
    match wheel.view {
        WheelView::Commands | WheelView::Breeds | WheelView::Pack => 8,
        WheelView::DogMenu => 3,
        WheelView::Variants => DOG_BREEDS
            .get(wheel.selected_breed)
            .map(|breed| breed.variant_count + 1)
            .unwrap_or(1),
    }
}

fn set_wheel_direction(wheel: &mut WheelState, dx: f32, dy: f32, option_count: usize) {
    let magnitude = dx.hypot(dy);
    let scale = if magnitude > 150.0 {
        150.0 / magnitude
    } else {
        1.0
    };

    wheel.dx = dx * scale;
    wheel.dy = dy * scale;

    if magnitude < 16.0 {
        wheel.selected = None;
        return;
    }

    let count = option_count.max(1) as f32;
    let pi = std::f32::consts::PI;
    let sector_width = 2.0 * pi / count;
    let angle = wheel.dy.atan2(wheel.dx);
    let sector = ((angle + pi * 0.5 + sector_width * 0.5).rem_euclid(2.0 * pi) / sector_width)
        .floor() as usize;

    wheel.selected = Some(sector.min(option_count.saturating_sub(1)) as u8);
}

fn wheel_back(wheel: &mut WheelState) {
    match wheel.view {
        WheelView::Variants => {
            wheel.view = WheelView::Breeds;
        }
        WheelView::Breeds | WheelView::Pack => {
            wheel.view = WheelView::DogMenu;
        }
        WheelView::DogMenu => {
            wheel.view = WheelView::Commands;
        }
        WheelView::Commands => {
            wheel.open = false;
            wheel.cancelled_until_release = true;
        }
    }

    wheel.selected = None;
    wheel.dx = 0.0;
    wheel.dy = 0.0;
}

// The action callback is intentionally empty: the script thread polls its held
// state through ActionsExt::is_down.
unsafe extern "C" fn companion_wheel_action(_user: usize, _id: ActionId) {}

struct ViceCityCompanion {
    host: Host,
    spawn_requested: AtomicBool,
    follow_requested: AtomicBool,
    stay_requested: AtomicBool,
    sit_requested: AtomicBool,
    lie_requested: AtomicBool,
    sniff_requested: AtomicBool,
    dig_requested: AtomicBool,
    scan_requested: AtomicBool,
    dismiss_requested: Mutex<Option<EntityRef>>,
    wheel: Mutex<WheelState>,
    focus_menu: Mutex<FocusInteractionMenuState>,
    vise_bridge: ViseBridgeMod,
    pending_targeted_command: Mutex<Option<PendingTargetedCommand>>,
    wheel_action_id: AtomicU32,
    selected_variant: AtomicU32,
    selection_path: PathBuf,
    runtime: Mutex<Runtime>,
    scenario_probe: Mutex<Option<ScenarioProbe>>,
    animal_scanner: Mutex<AnimalScenarioScanner>,
}

impl NativeMod for ViceCityCompanion {
    const HAS_OVERLAY: bool = true;
    const HAS_KEY_LISTENER: bool = true;
    const HAS_MOUSE_LISTENER: bool = true;
    const HAS_GAMEPAD_LISTENER: bool = true;

    fn init(host: Host) -> Result<Self, String> {
        let build = host.title_timestamp();

        if build != EXPECTED_BUILD {
            return Err(format!(
                "Vice City Companion currently supports game build {EXPECTED_BUILD}, found {build}."
            ));
        }

        if host.title_base() == 0 {
            return Err("The GTA VI image base is unavailable.".to_owned());
        }

        let data_dir = PathBuf::from(host.data_dir());
        if data_dir.as_os_str().is_empty() {
            return Err("PengVIn supplied an empty mod data directory.".to_owned());
        }

        fs::create_dir_all(&data_dir)
            .map_err(|e| format!("Could not create companion data directory: {e}"))?;

        let selection_path = data_dir.join("selected_dog_model.txt");
        let selected_variant = fs::read_to_string(&selection_path)
            .ok()
            .and_then(|saved| {
                DOG_VARIANTS
                    .iter()
                    .position(|variant| variant.model_name == saved.trim())
            })
            .unwrap_or_else(default_dog_variant);

        // Verify our model key against Kerosene's known MurmurHash3 implementation.
        debug_assert_eq!(model_key("player_story000_00"), 0x6B13B6B43F959856);
        debug_assert_eq!(model_key("crm_dog_shepherdgerman_m_00"), DOG_MODEL);

        host.log(
            LogLevel::Info,
            "Vice City Companion initialized. Command wheel: default F6 or Left Shoulder + Left Stick Click. Rebind in PengVIn Hotkeys.",
        );

        Ok(Self {
            host,
            spawn_requested: AtomicBool::new(false),
            follow_requested: AtomicBool::new(false),
            stay_requested: AtomicBool::new(false),
            sit_requested: AtomicBool::new(false),
            lie_requested: AtomicBool::new(false),
            sniff_requested: AtomicBool::new(false),
            dig_requested: AtomicBool::new(false),
            scan_requested: AtomicBool::new(false),
            dismiss_requested: Mutex::new(None),
            wheel: Mutex::new(WheelState::new()),
            focus_menu: Mutex::new(FocusInteractionMenuState::new()),
            vise_bridge: ViseBridgeMod::build(
                host.clone(),
                "Vice City Companion",
                Some(vise_plugin_init),
                Some(vise_plugin_shutdown),
                Some("scripts"),
                None,
            ),
            pending_targeted_command: Mutex::new(None),
            wheel_action_id: AtomicU32::new(0),
            selected_variant: AtomicU32::new(selected_variant as u32),
            selection_path,
            runtime: Mutex::new(Runtime::new()),
            scenario_probe: Mutex::new(None),
            animal_scanner: Mutex::new(AnimalScenarioScanner::new()),
        })
    }

    fn register(&self, host: Host) -> Result<(), String> {
        let action_id = host
            .actions()
            .action("companion_command_wheel", "Companion Command Wheel")
            .description(
                "Hold to open the companion radial menu. Aim with the mouse or right stick, then release to issue the command.",
            )
            .default_key(KeyChord::key(VK_F6))
            .default_pad(PadChord::new(
                PAD_LEFT_SHOULDER | PAD_LEFT_THUMB,
            ))
            .consume(true)
            .on_trigger(companion_wheel_action, 0)
            .ok_or_else(|| "Could not register the companion command wheel hotkey.".to_owned())?;

        // VISE may initialize the child plugin synchronously inside
        // register_bridge(), so publish the instance pointer first.
        COMPANION_INSTANCE.store(std::ptr::from_ref(self) as usize, Ordering::Release);

        self.vise_bridge.register_bridge();

        self.wheel_action_id.store(action_id, Ordering::Release);

        host.log(
            LogLevel::Info,
            "Command wheel hotkey registered. Defaults: F6 / Left Shoulder + Left Stick Click. Bindings can be changed in PengVIn Hotkeys.",
        );

        Ok(())
    }

    fn tick(&self, frame: u32, _dt: f64, player_ready: bool) {
        if !player_ready {
            return;
        }

        let natives = self.host.natives();

        // All native calls and task operations must happen on the title script thread.
        if !natives.on_script_thread() {
            return;
        }

        // The activation chord opens and holds the wheel. It no longer
        // confirms selections when released; A confirms while the wheel
        // remains open.
        // The activation chord is a toggle. Its press edge opens or closes
        // the menu; releasing the chord no longer closes it.
        let action_id = self.wheel_action_id.load(Ordering::Acquire);
        let wheel_held = action_id != 0 && self.host.actions_ext().is_down(action_id);

        let confirmed_selection = {
            let mut wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());

            let activation_pressed = wheel_held && !wheel.activation_down;
            wheel.activation_down = wheel_held;

            // A closed menu reached through B/Escape remains suppressed only
            // until the activation chord is released or pressed again.
            if !wheel_held {
                wheel.cancelled_until_release = false;
            }

            if activation_pressed {
                wheel.cancelled_until_release = false;

                // Toggle open/closed. Always start a fresh session at the
                // command page, while keeping the saved breed selection.
                wheel.open = !wheel.open;
                wheel.view = WheelView::Commands;
                wheel.page = 0;
                wheel.selected = None;
                wheel.dx = 0.0;
                wheel.dy = 0.0;
                wheel.confirm_pending = false;
            }

            if wheel.open && wheel.confirm_pending {
                wheel.confirm_pending = false;
                wheel
                    .selected
                    .map(|selected| (wheel.view, selected, wheel.page, wheel.selected_breed))
            } else {
                None
            }
        };

        if let Some((view, selection, page, selected_breed)) = confirmed_selection {
            match view {
                WheelView::Commands => {
                    match selection {
                        0 => self.spawn_requested.store(true, Ordering::Release),
                        1 => self.follow_requested.store(true, Ordering::Release),
                        2 => self.stay_requested.store(true, Ordering::Release),
                        3 => self.sit_requested.store(true, Ordering::Release),
                        4 => self.lie_requested.store(true, Ordering::Release),
                        5 => self.sniff_requested.store(true, Ordering::Release),
                        6 => self.dig_requested.store(true, Ordering::Release),
                        7 => {
                            let mut wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());
                            wheel.view = WheelView::DogMenu;
                            wheel.page = 0;
                            wheel.selected = None;
                            wheel.dx = 0.0;
                            wheel.dy = 0.0;
                            self.host.toast("Dog options.", 1800);
                        }
                        _ => {}
                    }

                    let mut wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());
                    wheel.selected = None;
                    wheel.dx = 0.0;
                    wheel.dy = 0.0;
                }

                WheelView::DogMenu => {
                    let mut wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());

                    match selection {
                        0 => {
                            wheel.view = WheelView::Breeds;
                            wheel.page = 0;
                        }
                        1 => {
                            wheel.view = WheelView::Pack;
                            wheel.page = 0;
                        }
                        2 => {
                            wheel.view = WheelView::Commands;
                            wheel.page = 0;
                        }
                        _ => {}
                    }

                    wheel.selected = None;
                    wheel.dx = 0.0;
                    wheel.dy = 0.0;
                }

                WheelView::Breeds => {
                    let page_start = page * BREEDS_PER_PAGE;
                    let visible = DOG_BREEDS
                        .len()
                        .saturating_sub(page_start)
                        .min(BREEDS_PER_PAGE);
                    let pages = breed_page_count();

                    let mut wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());

                    if (selection as usize) < visible {
                        wheel.selected_breed = page_start + selection as usize;
                        wheel.view = WheelView::Variants;
                    } else {
                        match selection {
                            5 => {
                                wheel.page = (page + pages - 1) % pages;
                            }
                            6 => {
                                wheel.page = (page + 1) % pages;
                            }
                            7 => {
                                wheel.view = WheelView::DogMenu;
                                wheel.page = 0;
                            }
                            _ => {}
                        }
                    }

                    wheel.selected = None;
                    wheel.dx = 0.0;
                    wheel.dy = 0.0;
                }

                WheelView::Variants => {
                    if let Some(breed) = DOG_BREEDS.get(selected_breed) {
                        if (selection as usize) < breed.variant_count {
                            let index = breed.first_variant + selection as usize;

                            self.selected_variant.store(index as u32, Ordering::Release);

                            if let Err(error) =
                                fs::write(&self.selection_path, DOG_VARIANTS[index].model_name)
                            {
                                self.host.log(
                                    LogLevel::Info,
                                    &format!("Could not save the selected dog model: {error}"),
                                );
                            }

                            self.host.toast(
                                &format!(
                                    "Selected {}. Call will use this model next time.",
                                    dog_variant_display(index)
                                ),
                                3000,
                            );

                            let mut wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());
                            wheel.view = WheelView::Commands;
                            wheel.page = 0;
                            wheel.selected = None;
                            wheel.dx = 0.0;
                            wheel.dy = 0.0;
                        } else if selection as usize == breed.variant_count {
                            let mut wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());
                            wheel.view = WheelView::Breeds;
                            wheel.selected = None;
                            wheel.dx = 0.0;
                            wheel.dy = 0.0;
                        }
                    }
                }

                WheelView::Pack => {
                    let pack_len = self
                        .runtime
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .dogs
                        .len();

                    let page_start = page * PACK_PAGE_SIZE;
                    let visible = pack_len.saturating_sub(page_start).min(PACK_PAGE_SIZE);
                    let pages = pack_page_count(pack_len);

                    if (selection as usize) < visible {
                        let index = page_start + selection as usize;

                        let target = self
                            .runtime
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .dogs
                            .get(index)
                            .map(|dog| dog.entity);

                        if let Some(target) = target {
                            *self
                                .dismiss_requested
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = Some(target);
                        }
                    } else {
                        let mut wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());

                        match selection {
                            5 => {
                                wheel.page = (page + pages - 1) % pages;
                            }
                            6 => {
                                wheel.page = (page + 1) % pages;
                            }
                            7 => {
                                wheel.view = WheelView::DogMenu;
                                wheel.page = 0;
                            }
                            _ => {}
                        }
                    }

                    let mut wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());
                    wheel.selected = None;
                    wheel.dx = 0.0;
                    wheel.dy = 0.0;
                }
            }
        }

        let mut runtime = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        self.tick_scenario_probe(&natives, frame);
        self.tick_focus_interaction_menu(&natives, frame, &runtime);

        // Forget entities removed by the game, missions, or other mods.
        runtime.dogs.retain(|dog| {
            let exists =
                unsafe { natives.call::<1>(DOES_ENTITY_EXIST, &[dog.entity.0, dog.entity.1]) };

            // A failed lookup is not proof that the entity was deleted.
            let keep = exists.map_or(true, |result| result[0] != 0);

            if !keep {
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "Companion {} no longer exists; removing its saved handle.",
                        dog_variant_display(dog.variant)
                    ),
                );
            }

            keep
        });

        // A removed dog no longer needs ride cleanup; its entity is gone.
        if runtime
            .ride
            .is_some_and(|ride| !runtime.dogs.iter().any(|dog| dog.entity == ride.dog))
        {
            self.host.log(
                LogLevel::Info,
                "Ride state cleared because its companion no longer exists in the pack.",
            );
            runtime.ride = None;
        }

        // Stop the scenario scanner if its target has left the pack.
        let scanner_target = self
            .animal_scanner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dog;

        if scanner_target.is_some_and(|target| !runtime.dogs.iter().any(|dog| dog.entity == target))
        {
            let mut scanner = self
                .animal_scanner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            scanner.active = false;
            scanner.pending = None;
            scanner.dog = None;
            self.host
                .toast("Scenario scan stopped because its dog left the pack.", 2500);
        }

        // Dismiss the exact entity selected in the roster. The request stores
        // its handle, not a vector index, so pruning cannot shift the target.
        let dismiss_target = self
            .dismiss_requested
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        if let Some(target) = dismiss_target {
            if let Some(index) = runtime.dogs.iter().position(|dog| dog.entity == target) {
                let dog = runtime.dogs[index];

                let detached = if runtime.ride.is_some_and(|ride| ride.dog == dog.entity) {
                    self.detach_active_ride(&natives, &mut runtime.ride, "companion dismissed")
                } else {
                    true
                };

                if !detached {
                    self.host.toast(
                        "Could not dismiss the dog because it is still attached to the vehicle.",
                        3500,
                    );
                } else if self.delete_companion_entity(&natives, dog.entity) {
                    runtime.dogs.remove(index);

                    self.host.toast(
                        &format!(
                            "Dismissed {}. {} dog(s) remain in your pack.",
                            dog_variant_display(dog.variant),
                            runtime.dogs.len()
                        ),
                        3000,
                    );
                } else {
                    self.host.toast(
                        &format!(
                            "Could not dismiss {}. The game kept the ped.",
                            dog_variant_display(dog.variant)
                        ),
                        3500,
                    );
                }
            } else {
                self.host.toast("That dog is no longer in your pack.", 2500);
            }
        }

        self.tick_targeted_menu_command(&natives, frame, &mut runtime);
        self.tick_active_ride(&natives, &mut runtime, frame);

        // Commands are broadcast to every current companion.
        let dig_requested = self.dig_requested.swap(false, Ordering::AcqRel);
        let sniff_requested = self.sniff_requested.swap(false, Ordering::AcqRel);
        let sit_requested = self.sit_requested.swap(false, Ordering::AcqRel);
        let lie_requested = self.lie_requested.swap(false, Ordering::AcqRel);
        let stay_requested = self.stay_requested.swap(false, Ordering::AcqRel);
        let follow_requested = self.follow_requested.swap(false, Ordering::AcqRel);

        let command = if dig_requested {
            Some(0)
        } else if sniff_requested {
            Some(1)
        } else if sit_requested {
            Some(2)
        } else if lie_requested {
            Some(3)
        } else if stay_requested {
            Some(4)
        } else if follow_requested {
            Some(5)
        } else {
            None
        };

        if command.is_some() && runtime.ride.is_some() {
            self.detach_active_ride(&natives, &mut runtime.ride, "pack command");
        }

        if let Some(command) = command {
            let count = runtime.dogs.len();

            if count == 0 {
                self.host
                    .toast("Call a dog before issuing pack commands.", 2500);
            } else {
                for (slot, dog) in runtime.dogs.iter().copied().enumerate() {
                    if runtime.ride.is_some_and(|ride| ride.dog == dog.entity) {
                        self.host.log(
                            LogLevel::Info,
                            "Skipped a pack command because the riding dog could not be detached.",
                        );
                        continue;
                    }

                    match command {
                        0 => self.command_scenario(
                            &natives,
                            dog.entity,
                            SCENARIO_DOG_DIG,
                            "dig",
                            frame,
                        ),
                        1 => self.command_scenario(
                            &natives,
                            dog.entity,
                            SCENARIO_DOG_SNIFF,
                            "sniff",
                            frame,
                        ),
                        2 => self.command_scenario(
                            &natives,
                            dog.entity,
                            SCENARIO_DOG_SIT,
                            "sit",
                            frame,
                        ),
                        3 => self.command_scenario(
                            &natives,
                            dog.entity,
                            SCENARIO_DOG_REST,
                            "lie down",
                            frame,
                        ),
                        4 => self.command_stay(&natives, dog.entity),
                        5 => self.command_follow(&natives, dog.entity, slot),
                        _ => {}
                    }
                }

                let label = match command {
                    0 => "dig",
                    1 => "sniff",
                    2 => "sit",
                    3 => "lie down",
                    4 => "stay",
                    _ => "follow",
                };

                self.host.toast(
                    &format!("Sent {label} to your pack ({count} dog(s))."),
                    2200,
                );
            }
        }

        let scan_dog = runtime.dogs.first().map(|dog| dog.entity);
        self.tick_animal_scenario_scan(&natives, frame, scan_dog);

        // F8 and CALL add one dog at a time. The asynchronous creation
        // pipeline remains single-flight, while the completed pack can hold 10.
        if self.spawn_requested.swap(false, Ordering::AcqRel) {
            if runtime.dogs.len() >= MAX_COMPANIONS {
                self.host
                    .toast("Your pack is full. The maximum is 10 dogs.", 3000);
            } else if matches!(&runtime.phase, SpawnPhase::Idle) {
                let variant = self.selected_variant.load(Ordering::Acquire) as usize;
                let variant = if variant < DOG_VARIANTS.len() {
                    variant
                } else {
                    default_dog_variant()
                };

                let model = dog_model_hash(variant);
                let display = dog_variant_display(variant);

                runtime.phase = SpawnPhase::LoadingModel {
                    started: frame,
                    model,
                    variant,
                };

                self.host.toast(&format!("Calling your {display}..."), 2500);
                self.host
                    .log(LogLevel::Info, &format!("Dog spawn requested: {display}."));
            } else {
                self.host
                    .toast("A dog is already being created. Please wait.", 2000);
            }
        }

        let phase = std::mem::replace(&mut runtime.phase, SpawnPhase::Idle);

        match phase {
            SpawnPhase::Idle => {}

            SpawnPhase::LoadingModel {
                started,
                model,
                variant,
            } => {
                self.tick_model_loading(&natives, &mut runtime, frame, started, model, variant);
            }

            SpawnPhase::CreatingPed {
                mut holder,
                started,
                model,
                variant,
            } => {
                self.tick_ped_creation(
                    &natives,
                    &mut runtime,
                    frame,
                    &mut holder,
                    started,
                    model,
                    variant,
                );
            }
        }
    }

    fn on_key(&self, vk: u8, down: bool, _repeats: u16, modifiers: u8) -> bool {
        // Escape moves back one level. At the main menu it cancels the wheel.
        if vk == 0x1B && down {
            let mut wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());

            if wheel.open {
                wheel_back(&mut wheel);
                return true;
            }
        }

        let wheel_suppresses_input = {
            let wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());
            wheel.open || wheel.cancelled_until_release
        };

        if wheel_suppresses_input {
            return true;
        }

        let request = match vk {
            0x76 if modifiers == (MOD_CTRL | MOD_SHIFT) => &self.scan_requested, // Ctrl+Shift+F7
            0x77 => &self.spawn_requested,                                       // F8
            0x78 if modifiers == (MOD_CTRL | MOD_SHIFT) => &self.sit_requested,
            0x79 if modifiers == (MOD_CTRL | MOD_SHIFT) => &self.lie_requested,
            0x78 if modifiers & MOD_CTRL != 0 => return true,
            0x78 => &self.follow_requested, // F9
            0x79 if modifiers & MOD_CTRL != 0 => return true,
            0x79 => &self.stay_requested, // F10
            _ => return false,
        };

        if down {
            request.store(true, Ordering::Release);
        }

        true
    }

    fn on_mouse(&self, _buttons: u8, dx: i32, dy: i32, _wheel: i32) -> bool {
        let mut wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());

        if wheel.cancelled_until_release {
            return true;
        }

        if !wheel.open {
            return false;
        }

        let next_x = wheel.dx + dx as f32;
        let next_y = wheel.dy + dy as f32;
        let count = wheel_option_count(&wheel);
        set_wheel_direction(&mut wheel, next_x, next_y, count);

        true
    }

    fn on_gamepad(&self, _slot: u32, connected: bool, pad: &mut Pad) -> u32 {
        if !connected {
            return 0;
        }

        let command_menu_open = self
            .focus_menu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .menu_target
            .is_some();

        let mut wheel = self.wheel.lock().unwrap_or_else(|e| e.into_inner());

        // Track button edges even while the wheel is closed. This prevents
        // a button already held during activation from confirming instantly.
        let back_held = pad.buttons & PAD_B != 0;
        let confirm_held = pad.buttons & PAD_A != 0;

        let back_pressed = back_held && !wheel.back_down;
        let confirm_pressed = confirm_held && !wheel.confirm_down;

        wheel.back_down = back_held;
        wheel.confirm_down = confirm_held;

        if !wheel.open && !wheel.cancelled_until_release {
            if command_menu_open {
                // Command Companion uses D-pad navigation only.
                // Preserve D-pad and A/B buttons; suppress both analog sticks.
                pad.left_x = 0.0;
                pad.left_y = 0.0;
                pad.right_x = 0.0;
                pad.right_y = 0.0;
            }
            return 0;
        }

        if wheel.open {
            // Update the selection from the right stick before confirming,
            // so a simultaneous direction change and A press use the new item.
            let stick_x = pad.right_x.clamp(-1.0, 1.0);
            let stick_y = (-pad.right_y).clamp(-1.0, 1.0);

            if stick_x.hypot(stick_y) > 0.20 {
                let count = wheel_option_count(&wheel);
                set_wheel_direction(&mut wheel, stick_x * 150.0, stick_y * 150.0, count);
            }

            if back_pressed {
                wheel_back(&mut wheel);
            } else if confirm_pressed && wheel.selected.is_some() {
                wheel.confirm_pending = true;
            }
        }

        // Freeze player movement, camera movement, and triggers while the
        // menu is active. The right stick is used only for menu navigation.
        pad.left_x = 0.0;
        pad.left_y = 0.0;
        pad.right_x = 0.0;
        pad.right_y = 0.0;
        pad.left_trigger = 0.0;
        pad.right_trigger = 0.0;

        // Do not let menu navigation buttons reach the game.
        u32::MAX
    }

    fn overlay(&self, surface: &Overlay) {
        let state = *self.wheel.lock().unwrap_or_else(|e| e.into_inner());

        if !state.open {
            return;
        }

        let current_variant = self.selected_variant.load(Ordering::Acquire) as usize;
        let current_display = dog_variant_display(current_variant);

        let pack = self
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dogs
            .clone();

        let (title, labels, centre_title, centre_subtitle) = match state.view {
            WheelView::Commands => (
                "COMPANION COMMANDS".to_owned(),
                [
                    "CALL", "FOLLOW", "STAY", "SIT", "LIE DOWN", "SNIFF", "DIG", "DOG MENU",
                ]
                .iter()
                .map(|label| (*label).to_owned())
                .collect::<Vec<_>>(),
                "YOUR PACK".to_owned(),
                format!("{} / {} DOGS", pack.len(), MAX_COMPANIONS),
            ),

            WheelView::DogMenu => (
                "DOG OPTIONS".to_owned(),
                vec![
                    "CHOOSE BREED".to_owned(),
                    "MANAGE PACK".to_owned(),
                    "BACK".to_owned(),
                ],
                "YOUR PACK".to_owned(),
                format!("{} / {} DOGS", pack.len(), MAX_COMPANIONS),
            ),

            WheelView::Breeds => {
                let page_start = state.page * BREEDS_PER_PAGE;
                let pages = breed_page_count();
                let mut labels = Vec::with_capacity(8);

                for slot in 0..BREEDS_PER_PAGE {
                    let index = page_start + slot;
                    labels.push(
                        DOG_BREEDS
                            .get(index)
                            .map(|breed| breed.name.to_owned())
                            .unwrap_or_default(),
                    );
                }

                labels.push("PREV PAGE".to_owned());
                labels.push("NEXT PAGE".to_owned());
                labels.push("BACK".to_owned());

                (
                    format!("CHOOSE A BREED  {}/{}", state.page + 1, pages),
                    labels,
                    "NEXT DOG".to_owned(),
                    current_display.clone(),
                )
            }

            WheelView::Variants => {
                let breed = &DOG_BREEDS[state.selected_breed.min(DOG_BREEDS.len() - 1)];
                let mut labels = DOG_VARIANTS
                    [breed.first_variant..breed.first_variant + breed.variant_count]
                    .iter()
                    .map(|variant| variant.label.to_uppercase())
                    .collect::<Vec<_>>();

                labels.push("BACK".to_owned());

                (
                    format!("{}  -  VARIANT", breed.name.to_uppercase()),
                    labels,
                    "NEXT DOG".to_owned(),
                    current_display.clone(),
                )
            }

            WheelView::Pack => {
                let page_start = state.page * PACK_PAGE_SIZE;
                let pages = pack_page_count(pack.len());
                let mut labels = Vec::with_capacity(8);

                for slot in 0..PACK_PAGE_SIZE {
                    let index = page_start + slot;
                    labels.push(
                        pack.get(index)
                            .map(|_| format!("DOG {}", index + 1))
                            .unwrap_or_default(),
                    );
                }

                if pack.is_empty() {
                    labels[0] = "PACK EMPTY".to_owned();
                }

                labels.push("PREV PAGE".to_owned());
                labels.push("NEXT PAGE".to_owned());
                labels.push("BACK".to_owned());

                let subtitle = match state.selected {
                    Some(index) if (index as usize) < PACK_PAGE_SIZE => pack
                        .get(page_start + index as usize)
                        .map(|dog| dog_variant_display(dog.variant))
                        .unwrap_or_else(|| "SELECT A DOG TO DISMISS".to_owned()),
                    Some(5) => "PREVIOUS PAGE".to_owned(),
                    Some(6) => "NEXT PAGE".to_owned(),
                    Some(7) => "BACK TO DOG MENU".to_owned(),
                    _ => "SELECT A DOG TO DISMISS".to_owned(),
                };

                (
                    format!("MANAGE PACK  {}/{}", state.page + 1, pages),
                    labels,
                    "PACK ROSTER".to_owned(),
                    subtitle,
                )
            }
        };

        let cx = surface.width * 0.5;
        let cy = surface.height * 0.5;
        let pi = std::f32::consts::PI;
        let option_count = labels.len().max(1);

        surface.rect(
            0.0,
            0.0,
            surface.width,
            surface.height,
            [0.0, 0.0, 0.0, 0.18],
            0.0,
        );

        surface.circle(cx, cy, 190.0, [0.025, 0.040, 0.060, 0.95], 0.0);
        surface.circle(cx, cy, 190.0, [0.28, 0.42, 0.55, 0.96], 2.0);

        surface.text(cx, cy - 222.0, &title, 0.68, [0.92, 0.95, 0.98, 1.0], 1);

        for (i, label) in labels.iter().enumerate() {
            if label.trim().is_empty() {
                continue;
            }

            let angle = -pi * 0.5 + i as f32 * (2.0 * pi / option_count as f32);
            let x = cx + angle.cos() * 122.0;
            let y = cy + angle.sin() * 122.0;
            let active = state.selected == Some(i as u8);

            surface.line(cx, cy, x, y, [0.32, 0.43, 0.54, 0.62], 2.0);

            let fill = if active {
                [0.72, 0.48, 0.19, 1.0]
            } else {
                [0.085, 0.13, 0.18, 0.98]
            };

            let outline = if active {
                [1.0, 0.80, 0.48, 1.0]
            } else {
                [0.40, 0.54, 0.66, 0.95]
            };

            let text = if active {
                [1.0, 0.98, 0.91, 1.0]
            } else {
                [0.86, 0.91, 0.96, 1.0]
            };

            let scale = if label.len() > 22 {
                0.34
            } else if label.len() > 17 {
                0.40
            } else if label.len() > 11 {
                0.50
            } else {
                0.66
            };

            surface.circle(x, y, 43.0, fill, 0.0);
            surface.circle(x, y, 43.0, outline, 2.0);
            surface.text(x, y - 5.0, label, scale, text, 1);
        }

        surface.circle(
            cx + state.dx,
            cy + state.dy,
            7.0,
            [0.98, 0.82, 0.53, 1.0],
            0.0,
        );

        surface.circle(cx, cy, 48.0, [0.045, 0.070, 0.095, 1.0], 0.0);
        surface.circle(cx, cy, 48.0, [0.48, 0.61, 0.72, 1.0], 2.0);

        surface.text(
            cx,
            cy - 12.0,
            &centre_title,
            0.55,
            [0.91, 0.95, 0.98, 1.0],
            1,
        );

        let centre_choice = state
            .selected
            .and_then(|index| labels.get(index as usize))
            .map(|label| label.as_str())
            .unwrap_or("MOVE TO SELECT");

        surface.text(cx, cy + 8.0, centre_choice, 0.43, [1.0, 0.82, 0.55, 1.0], 1);

        surface.text(
            cx,
            cy + 218.0,
            &centre_subtitle,
            0.43,
            [0.84, 0.89, 0.94, 0.95],
            1,
        );

        surface.text(
            cx,
            cy + 240.0,
            "MOUSE / RIGHT STICK TO SELECT",
            0.43,
            [0.84, 0.89, 0.94, 0.95],
            1,
        );

        surface.text(
            cx,
            cy + 260.0,
            "RELEASE TO CONFIRM  -  ESC / B TO GO BACK",
            0.39,
            [0.84, 0.89, 0.94, 0.95],
            1,
        );
    }

    fn shutdown(&self) {
        {
            let mut runtime = self.runtime.lock().unwrap_or_else(|e| e.into_inner());

            if runtime.ride.is_some() {
                let natives = self.host.natives();

                if natives.on_script_thread() {
                    self.detach_active_ride(&natives, &mut runtime.ride, "plugin shutdown");
                } else {
                    self.host.log(
                        LogLevel::Info,
                        "Shutdown: a companion may still be attached to a vehicle. Native detachment was skipped because shutdown is not on the title script thread; use Ride / Get out before unloading when possible.",
                    );
                }
            }
        }

        {
            let _callback_guard = VISE_CALLBACK_GUARD
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            unsubscribe_vise_command_subscription();

            COMPANION_INSTANCE.store(0, Ordering::Release);
        }

        self.vise_bridge.shutdown_bridge();

        self.host.log(
            LogLevel::Info,
            "Vice City Companion shutting down. Existing companion entities are left in the world.",
        );
    }
}

fn entity_ref_hex(entity: EntityRef) -> String {
    use std::fmt::Write as _;

    let mut output = String::with_capacity(32);
    for byte in entity
        .0
        .to_le_bytes()
        .into_iter()
        .chain(entity.1.to_le_bytes())
    {
        write!(&mut output, "{byte:02x}").expect("writing to String cannot fail");
    }
    output
}

fn parse_entity_ref_hex(value: &str) -> Option<EntityRef> {
    if value.len() != 32 {
        return None;
    }

    let mut bytes = [0u8; 16];
    for (index, pair) in value.as_bytes().chunks_exact(2).enumerate() {
        let pair = std::str::from_utf8(pair).ok()?;
        bytes[index] = u8::from_str_radix(pair, 16).ok()?;
    }

    Some((
        u64::from_le_bytes(bytes[..8].try_into().ok()?),
        u64::from_le_bytes(bytes[8..].try_into().ok()?),
    ))
}

unsafe extern "C" fn on_vise_command_event(
    user: *mut c_void,
    _name: ViseStrView,
    payload: ViseStrView,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _callback_guard = VISE_CALLBACK_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let instance = COMPANION_INSTANCE.load(Ordering::Acquire);

        if user.is_null()
            || instance == 0
            || user as usize != instance
            || payload.data.is_null()
            || payload.len == 0
            || payload.len > 1024
        {
            return;
        }

        // VISE event views are borrowed and valid only for this callback.
        let bytes = unsafe { slice::from_raw_parts(payload.data.cast::<u8>(), payload.len) };

        let Ok(payload_text) = str::from_utf8(bytes) else {
            return;
        };

        // The callback user pointer is the live NativeMod instance.
        let companion = unsafe { &*(user.cast::<ViceCityCompanion>()) };

        handle_vise_menu_command(companion, payload_text);
    }));
}

fn handle_vise_menu_command(companion: &ViceCityCompanion, payload: &str) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
        return;
    };

    let Some(command) = value.get("command").and_then(|v| v.as_str()) else {
        return;
    };

    let Some(entity_hex) = value.get("entity").and_then(|v| v.as_str()) else {
        return;
    };

    let Some(entity) = parse_entity_ref_hex(entity_hex) else {
        return;
    };

    if command == "menu_open" {
        // Latch only if the menu opened for the companion currently in focus.
        let mut state = companion
            .focus_menu
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        if state.target == Some(entity) {
            state.menu_target = Some(entity);
        }

        return;
    }

    if command == "menu_close" {
        // A selection emits its command immediately before menu_close.
        // Keep the context latched until the tick consumes the command.
        let pending = companion
            .pending_targeted_command
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let command_waiting = pending.is_some_and(|request| request.entity == entity);

        drop(pending);

        if !command_waiting {
            let mut state = companion
                .focus_menu
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            if state.menu_target == Some(entity) {
                state.menu_target = None;
            }
        }

        return;
    }

    // Convert the Luau menu name into a typed, individual-companion request.
    let command = match command {
        "ride" => TargetedCommand::Ride,
        "follow" => TargetedCommand::Follow,
        "stay" => TargetedCommand::Stay,
        "sit" => TargetedCommand::Sit,
        "lie_down" => TargetedCommand::LieDown,
        "sniff" => TargetedCommand::Sniff,
        "dig" => TargetedCommand::Dig,
        _ => return,
    };

    let mut pending = companion
        .pending_targeted_command
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    let valid_context = {
        let state = companion
            .focus_menu
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        state.target == Some(entity) && state.menu_target == Some(entity)
    };

    if valid_context {
        *pending = Some(PendingTargetedCommand { entity, command });
    }
}

fn pack_floats(a: f32, b: f32) -> u64 {
    u64::from(a.to_bits()) | (u64::from(b.to_bits()) << 32)
}

// ATTACH_ENTITY_TO_ENTITY GTA VI argument cells:
// child Entity[2], parent Entity[2], bone i32, offset Vec3[2],
// rotation Vec3[2], four bools, vertexIndex i32.
// Kerosene's generic entity attachment path uses isPed=false.
fn ride_attachment_args(dog: EntityRef, vehicle: EntityRef) -> [u64; 14] {
    [
        dog.0,
        dog.1,
        vehicle.0,
        vehicle.1,
        0, // Root bone index, matching Kerosene.
        pack_floats(0.0, RIDE_OFFSET_REAR),
        pack_floats(RIDE_OFFSET_HEIGHT, 0.0),
        pack_floats(0.0, 0.0),
        pack_floats(0.0, 0.0),
        0, // p9
        0, // useSoftPinning
        0, // collision
        0, // isPed: Kerosene's generic entity attachment path
        2, // vertexIndex, matching Kerosene
    ]
}

// GTA VI GET_VEHICLE_PED_IS_USING argument layout.
// EntityRef occupies two slots; p1 is the third Boolean slot.
// Both values are probed and the successful choice is retained.
fn vehicle_ped_is_using_args(ped: EntityRef, p1: bool) -> [u64; 3] {
    [ped.0, ped.1, u64::from(p1)]
}

fn read_u64(host: Host, address: usize) -> Option<u64> {
    let mut bytes = [0u8; 8];
    host.memory()
        .read(address, &mut bytes)
        .then(|| u64::from_le_bytes(bytes))
}

fn read_u32(host: Host, address: usize) -> Option<u32> {
    let mut bytes = [0u8; 4];
    host.memory()
        .read(address, &mut bytes)
        .then(|| u32::from_le_bytes(bytes))
}

// Reproduces Kerosene's GTA VI MurmurHash3_x64_128 low-64-bit model key.
fn model_key(name: &str) -> u64 {
    let name = name.to_ascii_lowercase();
    let data = name.as_bytes();

    const C1: u64 = 0x87C3_7B91_1142_53D5;
    const C2: u64 = 0x4CF5_AD43_2745_937F;

    let mut h1 = 0u64;
    let mut h2 = 0u64;

    let blocks = data.len() / 16;

    for block in data[..blocks * 16].chunks_exact(16) {
        let mut k1 = u64::from_le_bytes(block[0..8].try_into().unwrap());
        let mut k2 = u64::from_le_bytes(block[8..16].try_into().unwrap());

        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
        h1 = h1.rotate_left(27);
        h1 = h1.wrapping_add(h2);
        h1 = h1.wrapping_mul(5).wrapping_add(0x52DC_E729);

        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
        h2 = h2.rotate_left(31);
        h2 = h2.wrapping_add(h1);
        h2 = h2.wrapping_mul(5).wrapping_add(0x3849_5AB5);
    }

    let tail = &data[blocks * 16..];

    let mut k1 = 0u64;
    let mut k2 = 0u64;

    for (i, byte) in tail.iter().take(8).enumerate() {
        k1 |= u64::from(*byte) << (i * 8);
    }

    for (i, byte) in tail.iter().skip(8).enumerate() {
        k2 |= u64::from(*byte) << (i * 8);
    }

    if tail.len() > 8 {
        k2 = k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 ^= k2;
    }

    if !tail.is_empty() {
        k1 = k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 ^= k1;
    }

    h1 ^= data.len() as u64;
    h2 ^= data.len() as u64;

    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);

    h1 = fmix64(h1);
    h2 = fmix64(h2);

    h1.wrapping_add(h2)
}

fn fmix64(mut k: u64) -> u64 {
    k ^= k >> 33;
    k = k.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    k ^= k >> 33;
    k = k.wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    k ^= k >> 33;
    k
}

// Finds the ped creation task token in the active script program.
fn find_ped_task_token(host: Host, thread: usize) -> Option<u32> {
    if thread < 0x10000 {
        return None;
    }

    let frame = read_u64(host, thread.checked_add(0x48)?)? as usize;
    if frame < 0x10000 {
        return None;
    }

    let program = read_u64(host, frame.checked_add(8)?)? as usize;

    if let Some((cached_program, token)) =
        *PED_TOKEN_CACHE.lock().unwrap_or_else(|e| e.into_inner())
    {
        if cached_program == program {
            return Some(token);
        }
    }
    if program < 0x10000 {
        return None;
    }

    let table = read_u64(host, program.checked_add(0x148)?)? as usize;
    let count = read_u32(host, program.checked_add(0x144)?)? as usize;

    if table < 0x10000 || count == 0 || count > 64 {
        return None;
    }

    for i in 0..count {
        let entry = table.checked_add(i.checked_mul(24)?)?;
        let owner = read_u64(host, entry)? as usize;

        if owner < 0x10000 {
            continue;
        }

        let records = read_u64(host, owner.checked_add(0x30)?)? as usize;
        let base = read_u32(host, entry.checked_add(0x10)?)?;
        let end = read_u32(host, entry.checked_add(0x14)?)?;

        if records < 0x10000 || end <= base || end - base > 200_000 {
            continue;
        }

        let mut first = base;

        while first < end {
            let n = ((end - first) as usize).min(1024);
            let byte_count = n.checked_mul(136)?;
            let offset = (first - base) as usize;
            let block_address = records.checked_add(offset.checked_mul(136)?)?;

            if host.memory().is_readable(block_address, byte_count) {
                let mut block = vec![0u8; byte_count];

                if host.memory().read(block_address, &mut block) {
                    for t in 0..n {
                        let at = t * 136 + 0x10;
                        let hash = u64::from_le_bytes(block[at..at + 8].try_into().ok()?);

                        if hash == PED_TASK_TYPE {
                            let token = first + t as u32;
                            if token != 0 {
                                *PED_TOKEN_CACHE.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some((program, token));
                                return Some(token);
                            }
                        }
                    }
                }
            }

            first += n as u32;
        }
    }

    None
}

// Resolves the managed object behind a strong handle. The TLS block is obtained
// again on every tick because the runtime can resume script work on another OS thread.
fn resolve_strong_handle(host: Host, handle: u32) -> Option<usize> {
    let memory = host.memory();
    let tls = memory.title_tls_block();

    if tls < 0x10000 {
        return None;
    }

    let heap = read_u64(host, tls.checked_add(0x1470)?)? as usize;
    if heap < 0x10000 {
        return None;
    }

    let slots = read_u64(host, heap.checked_add(0x1610)?)? as usize;
    let stride = read_u32(host, heap.checked_add(0x161C)?)? as usize;

    if slots < 0x10000 || stride == 0 || stride > 0x10000 {
        return None;
    }

    let index = ((handle >> 4) & 0x00FF_FFFF) as usize;
    let slot = slots.checked_add(index.checked_mul(stride)?)?;

    let object = read_u64(host, slot)? & 0x00FF_FFFF_FFFF_FFFF;
    (object >= 0x10000).then_some(object as usize)
}

impl ViceCityCompanion {
    fn entity_position(
        natives: &pengvin_mod::hooks::Natives,
        entity: EntityRef,
    ) -> Option<[f32; 3]> {
        let coords = unsafe { natives.call::<2>(GET_ENTITY_COORDS, &[entity.0, entity.1, 0]) }?;

        let position = [
            f32::from_bits(coords[0] as u32),
            f32::from_bits((coords[0] >> 32) as u32),
            f32::from_bits(coords[1] as u32),
        ];

        position
            .iter()
            .all(|value| value.is_finite())
            .then_some(position)
    }

    fn ride_vehicle_is_suitable(
        natives: &pengvin_mod::hooks::Natives,
        vehicle: EntityRef,
        player_position: [f32; 3],
        max_distance: f32,
    ) -> bool {
        if vehicle.0 | vehicle.1 == 0 {
            return false;
        }

        let exists = unsafe { natives.call::<1>(DOES_ENTITY_EXIST, &[vehicle.0, vehicle.1]) };
        if !exists.is_some_and(|result| result[0] != 0) {
            return false;
        }

        let stopped = unsafe { natives.call::<1>(IS_VEHICLE_STOPPED, &[vehicle.0, vehicle.1]) };
        if !stopped.is_some_and(|result| result[0] != 0) {
            return false;
        }

        // -1 is the driver's seat. Do not attach to a vehicle someone is driving.
        let driver_seat_free =
            unsafe { natives.call::<1>(IS_VEHICLE_SEAT_FREE, &[vehicle.0, vehicle.1, u64::MAX]) };
        if !driver_seat_free.is_some_and(|result| result[0] != 0) {
            return false;
        }

        let Some(position) = Self::entity_position(natives, vehicle) else {
            return false;
        };

        let dx = position[0] - player_position[0];
        let dy = position[1] - player_position[1];
        let dz = position[2] - player_position[2];
        let distance_squared = dx * dx + dy * dy + dz * dz;

        distance_squared.is_finite() && distance_squared <= max_distance * max_distance
    }

    fn select_ride_vehicle(
        natives: &pengvin_mod::hooks::Natives,
        player: EntityRef,
    ) -> Option<(EntityRef, &'static str)> {
        let player_position = Self::entity_position(natives, player)?;

        // Prefer the player's last-driven vehicle when nearby and suitable.
        let last_driven = unsafe { natives.call::<2>(GET_LAST_DRIVEN_VEHICLE, &[]) };

        if let Some(vehicle) = last_driven {
            let candidate = (vehicle[0], vehicle[1]);
            if Self::ride_vehicle_is_suitable(natives, candidate, player_position, 30.0) {
                return Some((candidate, "last_driven"));
            }
        }

        // Otherwise search a short radius around the player for a parked car.
        // Vector3 is packed into two native argument cells.
        let closest_args = [
            pack_floats(player_position[0], player_position[1]),
            pack_floats(player_position[2], 0.0),
            15.0f32.to_bits() as u64,
            0,  // Any vehicle model.
            70, // Vehicle search flags.
        ];

        let closest = unsafe { natives.call::<2>(GET_CLOSEST_VEHICLE, &closest_args) }?;

        let candidate = (closest[0], closest[1]);
        Self::ride_vehicle_is_suitable(natives, candidate, player_position, 15.0)
            .then_some((candidate, "nearest_parked"))
    }

    fn nearest_companion(
        natives: &pengvin_mod::hooks::Natives,
        runtime: &Runtime,
    ) -> Option<EntityRef> {
        let player = unsafe { natives.call::<2>(PLAYER_PED_ID, &[]) }?;
        if player[0] | player[1] == 0 {
            return None;
        }

        let player_position = Self::entity_position(natives, (player[0], player[1]))?;
        const MAX_DISTANCE_SQUARED: f32 = 25.0;

        let mut nearest: Option<(EntityRef, f32)> = None;
        for dog in &runtime.dogs {
            let Some(position) = Self::entity_position(natives, dog.entity) else {
                continue;
            };

            let dx = position[0] - player_position[0];
            let dy = position[1] - player_position[1];
            let dz = position[2] - player_position[2];
            let distance_squared = dx * dx + dy * dy + dz * dz;

            if !distance_squared.is_finite() || distance_squared > MAX_DISTANCE_SQUARED {
                continue;
            }

            if nearest.is_none_or(|(_, best)| distance_squared < best) {
                nearest = Some((dog.entity, distance_squared));
            }
        }

        nearest.map(|(entity, _)| entity)
    }

    fn tick_focus_interaction_menu(
        &self,
        natives: &pengvin_mod::hooks::Natives,
        frame: u32,
        runtime: &Runtime,
    ) {
        let wheel_open = self.wheel.lock().unwrap_or_else(|e| e.into_inner()).open;

        // Reuse the vehicle query already used by Ride. If the player or
        // vehicle query is unavailable, fail closed while a dog is riding.
        let player_in_vehicle = unsafe { natives.call::<2>(PLAYER_PED_ID, &[]) }
            .filter(|player| (player[0] | player[1]) != 0)
            .and_then(|player| {
                let player_ref = (player[0], player[1]);
                let using_default = unsafe {
                    natives.call::<2>(
                        GET_VEHICLE_PED_IS_USING,
                        &vehicle_ped_is_using_args(player_ref, false),
                    )
                };
                let using_any = unsafe {
                    natives.call::<2>(
                        GET_VEHICLE_PED_IS_USING,
                        &vehicle_ped_is_using_args(player_ref, true),
                    )
                };

                match (using_default, using_any) {
                    (Some(a), Some(b)) => Some(a != [0, 0] || b != [0, 0]),
                    (Some(a), None) => Some(a != [0, 0]),
                    (None, Some(b)) => Some(b != [0, 0]),
                    (None, None) => None,
                }
            })
            .unwrap_or(true);

        let ride_active = runtime.ride.is_some();
        let ride_menu_blocked = player_in_vehicle;

        // Select the nearest registered companion instead of relying on
        // GTA's transient interactive-focus state.
        let proximity_target = if wheel_open || ride_menu_blocked {
            None
        } else {
            Self::nearest_companion(natives, runtime)
        };
        let native_target = proximity_target;

        let mut state = self.focus_menu.lock().unwrap_or_else(|e| e.into_inner());

        let latched_target = state
            .menu_target
            .filter(|target| runtime.dogs.iter().any(|dog| dog.entity == *target));

        if state.menu_target.is_some() && latched_target.is_none() {
            state.menu_target = None;
        }

        // The open menu target takes priority over proximity changes, so a
        // nearby companion cannot steal the command while the list is open.
        let target = if ride_menu_blocked {
            None
        } else {
            latched_target.or(native_target)
        };

        let changed = target != state.target;
        let heartbeat_due =
            frame.wrapping_sub(state.last_sent_frame) >= FOCUS_EVENT_HEARTBEAT_FRAMES;
        let ride_state_changed =
            ride_active != state.ride_active || ride_menu_blocked != state.ride_menu_blocked;

        let mut event_result = None;

        if changed || heartbeat_due || ride_state_changed {
            let payload = serde_json::json!({
                "entity": target.map(entity_ref_hex).unwrap_or_default(),
                "ride_active": ride_active,
                "ride_menu_blocked": ride_menu_blocked,
            })
            .to_string();

            let relay_payload = serde_json::json!({
                "name": VISE_FOCUS_EVENT,
                "payload": payload,
            })
            .to_string();

            // VISE receives this PengVIn event and forwards it to its
            // host event bus, where the Luau listener is subscribed.
            let emitted = self
                .host
                .events()
                .emit(VISE_EMIT_EVENT_TOPIC, &relay_payload, 0);
            if changed {
                let target_text = target
                    .map(entity_ref_hex)
                    .unwrap_or_else(|| "none".to_owned());
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "VCC-DIAG relayed focus event target={} accepted={}",
                        target_text, emitted
                    ),
                );
            }
            event_result = Some(emitted);

            if emitted {
                state.target = target;
                state.ride_active = ride_active;
                state.ride_menu_blocked = ride_menu_blocked;
                state.last_sent_frame = frame;
            }
        }

        if frame % 120 == 0 {
            let proximity_target_text = proximity_target
                .map(entity_ref_hex)
                .unwrap_or_else(|| "none".to_owned());
            let companion_target_text = target
                .map(entity_ref_hex)
                .unwrap_or_else(|| "none".to_owned());

            self.host.log(
                LogLevel::Info,
                &format!(
                    "VCC-DIAG proximity frame={} wheel_open={} ride_active={} player_in_vehicle={} ride_menu_blocked={} dogs={} nearest_target={} companion_target={} changed={} heartbeat={} ride_state_changed={} event_emit={:?}",
                    frame,
                    wheel_open,
                    ride_active,
                    player_in_vehicle,
                    ride_menu_blocked,
                    runtime.dogs.len(),
                    proximity_target_text,
                    companion_target_text,
                    changed,
                    heartbeat_due,
                    ride_state_changed,
                    event_result,
                ),
            );
        }
    }

    fn tick_targeted_menu_command(
        &self,
        natives: &pengvin_mod::hooks::Natives,
        frame: u32,
        runtime: &mut Runtime,
    ) {
        // The VISE callback queues the selection; execute it once on the
        // companion tick, where native command tasks are processed.
        let request = self
            .pending_targeted_command
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        let Some(request) = request else {
            return;
        };

        // Only accept a selection latched to the dog that was focused when its
        // VISE list opened. Keep this latch until the queued command is consumed.
        let valid_context = {
            let mut state = self.focus_menu.lock().unwrap_or_else(|e| e.into_inner());
            let valid =
                state.target == Some(request.entity) && state.menu_target == Some(request.entity);
            if state.menu_target == Some(request.entity) {
                state.menu_target = None;
            }
            valid
        };

        if !valid_context || self.wheel.lock().unwrap_or_else(|e| e.into_inner()).open {
            return;
        }

        let Some(slot) = runtime
            .dogs
            .iter()
            .position(|dog| dog.entity == request.entity)
        else {
            self.host
                .toast("That companion is no longer in your pack.", 2500);
            return;
        };

        // A normal behavior command supersedes the sit-and-ride state.
        if !matches!(request.command, TargetedCommand::Ride)
            && runtime.ride.is_some_and(|ride| ride.dog == request.entity)
        {
            if !self.detach_active_ride(natives, &mut runtime.ride, "targeted companion command") {
                self.host.toast(
                    "Could not detach your companion; that command was not issued.",
                    3000,
                );
                return;
            }
        }

        let label = match request.command {
            TargetedCommand::Ride => "ride",
            TargetedCommand::Follow => "follow",
            TargetedCommand::Stay => "stay",
            TargetedCommand::Sit => "sit",
            TargetedCommand::LieDown => "lie down",
            TargetedCommand::Sniff => "sniff",
            TargetedCommand::Dig => "dig",
        };
        let dog_label = dog_variant_display(runtime.dogs[slot].variant);

        match request.command {
            TargetedCommand::Follow => self.command_follow(natives, request.entity, slot),
            TargetedCommand::Stay => self.command_stay(natives, request.entity),
            TargetedCommand::Sit => {
                self.command_scenario(natives, request.entity, SCENARIO_DOG_SIT, "sit", frame)
            }
            TargetedCommand::LieDown => self.command_scenario(
                natives,
                request.entity,
                SCENARIO_DOG_REST,
                "lie down",
                frame,
            ),
            TargetedCommand::Sniff => {
                self.command_scenario(natives, request.entity, SCENARIO_DOG_SNIFF, "sniff", frame)
            }
            TargetedCommand::Dig => {
                self.command_scenario(natives, request.entity, SCENARIO_DOG_DIG, "dig", frame);
            }
            TargetedCommand::Ride => {
                self.command_ride(natives, request.entity, frame, runtime);
            }
        }

        // Ride reports its own result because it can fail at several stages.
        if !matches!(request.command, TargetedCommand::Ride) {
            self.host
                .toast(&format!("Sent {label} to your {dog_label}."), 2200);
        }
    }

    fn command_ride(
        &self,
        natives: &pengvin_mod::hooks::Natives,
        dog: EntityRef,
        frame: u32,
        runtime: &mut Runtime,
    ) {
        // One companion may ride at a time. Selecting the current rider toggles
        // it off; selecting another dog first detaches the previous rider.
        if let Some(active) = runtime.ride {
            let same_dog = active.dog == dog;

            if !self.detach_active_ride(natives, &mut runtime.ride, "Ride / Get out command") {
                self.host
                    .toast("Could not detach the current riding companion.", 3000);
                return;
            }

            if same_dog {
                self.host
                    .toast("Your companion is out of the vehicle.", 2200);
                return;
            }
        }

        let Some(player) = (unsafe { natives.call::<2>(PLAYER_PED_ID, &[]) }) else {
            self.host
                .toast("Could not find the player character.", 2500);
            return;
        };

        if player[0] | player[1] == 0 {
            self.host
                .toast("The player character is unavailable.", 2500);
            return;
        }

        let player_ref = (player[0], player[1]);

        let Some((vehicle_ref, selection)) = Self::select_ride_vehicle(natives, player_ref) else {
            self.host.toast(
                "No suitable parked vehicle found nearby. Move closer to an empty parked car.",
                3500,
            );
            self.host.log(
                LogLevel::Info,
                "Ride cancelled: no nearby stopped vehicle with an empty driver seat was found.",
            );
            return;
        };

        self.host.log(
            LogLevel::Info,
            &format!(
                "Ride vehicle selected using {} lookup: {:?}",
                selection, vehicle_ref
            ),
        );

        let vehicle = (vehicle_ref.0, vehicle_ref.1);

        let vehicle_exists =
            unsafe { natives.call::<1>(DOES_ENTITY_EXIST, &[vehicle.0, vehicle.1]) };

        if !vehicle_exists.is_some_and(|result| result[0] != 0) {
            self.host
                .toast("The current vehicle could not be verified.", 3000);
            self.host.log(
                LogLevel::Info,
                "Ride: current vehicle failed the entity-existence check.",
            );
            return;
        }

        // Stop existing follow/ambient tasks without starting a new
        // scenario task that could compete with the vehicle attachment.
        let clear_tasks_called =
            unsafe { natives.call_void(CLEAR_PED_TASKS, &[dog.0, dog.1, 1, 0]) };

        // Match Kerosene's native-attachment setup: keep gravity enabled
        // and ensure the entity is not frozen before attaching it.
        let gravity_called =
            unsafe { natives.call_void(SET_ENTITY_HAS_GRAVITY, &[dog.0, dog.1, 1]) };

        let unfreeze_called =
            unsafe { natives.call_void(FREEZE_ENTITY_POSITION, &[dog.0, dog.1, 0]) };

        self.host.log(
            LogLevel::Info,
            &format!(
                "Ride pre-attachment setup: clear_tasks={}, gravity={}, unfreeze={}.",
                clear_tasks_called, gravity_called, unfreeze_called,
            ),
        );

        let args = ride_attachment_args(dog, vehicle);
        let attach_called = unsafe { natives.call_void(ATTACH_ENTITY_TO_ENTITY, &args) };

        if !attach_called {
            self.host
                .toast("The vehicle attachment native could not be called.", 3000);
            self.host.log(
                LogLevel::Info,
                "Ride: ATTACH_ENTITY_TO_ENTITY invocation failed.",
            );
            return;
        }

        // Suppress non-temporary AI events only while this companion rides.
        let event_blocking_called =
            unsafe { natives.call_void(SET_BLOCKING_OF_NON_TEMPORARY_EVENTS, &[dog.0, dog.1, 1]) };
        self.host.log(
            LogLevel::Info,
            &format!(
                "Ride event blocking enable request: native_called={}.",
                event_blocking_called,
            ),
        );

        let attached_to = unsafe { natives.call::<2>(GET_ENTITY_ATTACHED_TO, &[dog.0, dog.1]) };

        match attached_to {
            Some(parent) if parent == [vehicle.0, vehicle.1] => {
                runtime.ride = Some(RideState {
                    dog,
                    vehicle,
                    last_status_log_frame: frame,
                });

                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "Ride attachment verified: dog=0x{:016X}:0x{:016X}, vehicle=0x{:016X}:0x{:016X}, offset=(0.00, {:.2}, {:.2}).",
                        dog.0,
                        dog.1,
                        vehicle.0,
                        vehicle.1,
                        RIDE_OFFSET_REAR,
                        RIDE_OFFSET_HEIGHT,
                    ),
                );
                self.host
                    .toast("Your dog is attached to the vehicle.", 2500);
            }
            None => {
                // The attach call was dispatched but parent verification was
                // unavailable. Track it conservatively so exit cleanup can
                // still issue DETACH_ENTITY.
                runtime.ride = Some(RideState {
                    dog,
                    vehicle,
                    last_status_log_frame: frame,
                });

                self.host.log(
                    LogLevel::Info,
                    "Ride: attachment was dispatched, but GET_ENTITY_ATTACHED_TO returned no result; tracking it for cleanup.",
                );
                self.host.toast(
                    "Ride was requested, but attachment could not be verified. Check the dog before driving.",
                    4000,
                );
            }
            Some(parent) => {
                let cleanup_called =
                    unsafe { natives.call_void(DETACH_ENTITY, &[dog.0, dog.1, 0, 0]) };

                let after_cleanup =
                    unsafe { natives.call::<2>(GET_ENTITY_ATTACHED_TO, &[dog.0, dog.1]) };

                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "Ride attachment verification failed: expected vehicle 0x{:016X}:0x{:016X}, got 0x{:016X}:0x{:016X}; cleanup_called={}, cleanup_parent={:?}.",
                        vehicle.0,
                        vehicle.1,
                        parent[0],
                        parent[1],
                        cleanup_called,
                        after_cleanup,
                    ),
                );

                let attachment_detached = after_cleanup == Some([0, 0]);
                let event_unblocked = attachment_detached
                    && unsafe {
                        natives.call_void(SET_BLOCKING_OF_NON_TEMPORARY_EVENTS, &[dog.0, dog.1, 0])
                    };

                if attachment_detached && event_unblocked {
                    self.host.toast(
                        "The game did not attach your dog to this vehicle; cleanup was verified.",
                        3500,
                    );
                } else {
                    // Keep state if either attachment cleanup or event restoration
                    // still needs to be verified on a later script-thread tick.
                    runtime.ride = Some(RideState {
                        dog,
                        vehicle,
                        last_status_log_frame: frame,
                    });

                    if attachment_detached {
                        self.host.log(
                            LogLevel::Info,
                            "Ride attachment cleanup succeeded, but event restoration is pending.",
                        );
                        self.host.toast(
                            "Attachment removed; event restoration is being retried.",
                            3500,
                        );
                    } else {
                        self.host.toast(
                            "The attachment is unexpected and cleanup is unverified; tracking it for another cleanup attempt.",
                            4000,
                        );
                    }
                }
            }
        }
    }

    fn detach_active_ride(
        &self,
        natives: &pengvin_mod::hooks::Natives,
        active_ride: &mut Option<RideState>,
        reason: &str,
    ) -> bool {
        let Some(ride) = *active_ride else {
            return true;
        };

        // If the dog is already gone, there is nothing left to detach.
        let dog_exists = unsafe { natives.call::<1>(DOES_ENTITY_EXIST, &[ride.dog.0, ride.dog.1]) };

        if dog_exists.is_some_and(|result| result[0] == 0) {
            *active_ride = None;
            self.host.log(
                LogLevel::Info,
                &format!("Ride state cleared ({reason}): dog entity no longer exists."),
            );
            return true;
        }

        let expected_parent = [ride.vehicle.0, ride.vehicle.1];
        let parent_before =
            unsafe { natives.call::<2>(GET_ENTITY_ATTACHED_TO, &[ride.dog.0, ride.dog.1]) };

        if parent_before == Some([0, 0]) {
            let event_unblocked = unsafe {
                natives.call_void(
                    SET_BLOCKING_OF_NON_TEMPORARY_EVENTS,
                    &[ride.dog.0, ride.dog.1, 0],
                )
            };

            if event_unblocked {
                *active_ride = None;
                self.host.log(
                    LogLevel::Info,
                    &format!(
                        "Ride state cleared ({reason}): dog was already detached and event handling was restored."
                    ),
                );
                return true;
            }

            self.host.log(
                LogLevel::Info,
                &format!(
                    "Ride cleanup ({reason}): dog is detached, but event restoration could not be dispatched; retaining state for retry."
                ),
            );
            return false;
        }

        if parent_before.is_some_and(|parent| parent != expected_parent) {
            self.host.log(
                LogLevel::Info,
                &format!(
                    "Ride cleanup ({reason}): dog has an unexpected attachment parent {:?}; attempting detach.",
                    parent_before,
                ),
            );
        }

        let detach_called =
            unsafe { natives.call_void(DETACH_ENTITY, &[ride.dog.0, ride.dog.1, 0, 0]) };

        let parent_after =
            unsafe { natives.call::<2>(GET_ENTITY_ATTACHED_TO, &[ride.dog.0, ride.dog.1]) };

        // Only an explicit null parent proves that the dog is detached.
        // A different non-null parent means it is still attached elsewhere.
        let detached = parent_after == Some([0, 0]);

        let event_unblocked = if detached {
            unsafe {
                natives.call_void(
                    SET_BLOCKING_OF_NON_TEMPORARY_EVENTS,
                    &[ride.dog.0, ride.dog.1, 0],
                )
            }
        } else {
            false
        };

        if detached && event_unblocked {
            *active_ride = None;
            self.host.log(
                LogLevel::Info,
                &format!(
                    "Ride detached ({reason}): native_called={}, parent_after={:?}, event_unblocked={}.",
                    detach_called, parent_after, event_unblocked,
                ),
            );
        } else if detached {
            self.host.log(
                LogLevel::Info,
                &format!(
                    "Ride detached ({reason}), but event restoration was not dispatched; retaining ride state for retry."
                ),
            );
        } else {
            self.host.log(
                LogLevel::Info,
                &format!(
                    "Ride detach not yet verified ({reason}): native_called={}, parent_after={:?}; will retain ride state.",
                    detach_called,
                    parent_after,
                ),
            );
        }

        detached && event_unblocked
    }

    fn tick_active_ride(
        &self,
        natives: &pengvin_mod::hooks::Natives,
        runtime: &mut Runtime,
        frame: u32,
    ) {
        let Some(ride) = runtime.ride else {
            return;
        };

        let expected_parent = [ride.vehicle.0, ride.vehicle.1];
        let actual_parent =
            unsafe { natives.call::<2>(GET_ENTITY_ATTACHED_TO, &[ride.dog.0, ride.dog.1]) };

        if actual_parent == Some([0, 0]) {
            let event_unblocked = unsafe {
                natives.call_void(
                    SET_BLOCKING_OF_NON_TEMPORARY_EVENTS,
                    &[ride.dog.0, ride.dog.1, 0],
                )
            };

            if event_unblocked {
                runtime.ride = None;
                self.host.log(
                    LogLevel::Info,
                    "Ride attachment lost: no parent remains and event handling was restored. The monitor did not issue a detach.",
                );
            } else if frame.wrapping_sub(ride.last_status_log_frame) >= 120 {
                runtime.ride = Some(RideState {
                    dog: ride.dog,
                    vehicle: ride.vehicle,
                    last_status_log_frame: frame,
                });
                self.host.log(
                    LogLevel::Info,
                    "Ride attachment is gone, but event restoration could not be dispatched; the monitor will retry.",
                );
            }

            return;
        }

        let status = match actual_parent {
            Some(parent) if parent == expected_parent => "attached_to_recorded_vehicle",
            Some(_) => "attached_to_unexpected_parent",
            None => "parent_query_unavailable",
        };

        // Observe the attachment at a low frequency while riding.
        // No player-seat query or automatic detachment is used here.
        if frame.wrapping_sub(ride.last_status_log_frame) >= 120 {
            // Sample both entities using the coordinate layout already
            // used elsewhere in this mod: X/Y in cell 0, Z in cell 1.
            let dog_coords =
                unsafe { natives.call::<2>(GET_ENTITY_COORDS, &[ride.dog.0, ride.dog.1, 0]) };

            let vehicle_coords = unsafe {
                natives.call::<2>(GET_ENTITY_COORDS, &[ride.vehicle.0, ride.vehicle.1, 0])
            };

            let position_details = match (dog_coords, vehicle_coords) {
                (Some(dog_raw), Some(vehicle_raw)) => {
                    let decode = |raw: [u64; 2]| -> [f32; 3] {
                        [
                            f32::from_bits(raw[0] as u32),
                            f32::from_bits((raw[0] >> 32) as u32),
                            f32::from_bits(raw[1] as u32),
                        ]
                    };

                    let dog_pos = decode(dog_raw);
                    let vehicle_pos = decode(vehicle_raw);

                    let delta = [
                        dog_pos[0] - vehicle_pos[0],
                        dog_pos[1] - vehicle_pos[1],
                        dog_pos[2] - vehicle_pos[2],
                    ];

                    let separation =
                        (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt();

                    format!(
                        "dog_pos=({:.2},{:.2},{:.2}), vehicle_pos=({:.2},{:.2},{:.2}), delta=({:.2},{:.2},{:.2}), separation={:.2}m",
                        dog_pos[0],
                        dog_pos[1],
                        dog_pos[2],
                        vehicle_pos[0],
                        vehicle_pos[1],
                        vehicle_pos[2],
                        delta[0],
                        delta[1],
                        delta[2],
                        separation,
                    )
                }
                (dog_result, vehicle_result) => {
                    format!(
                        "coordinate_query_unavailable: dog={}, vehicle={}",
                        dog_result.is_some(),
                        vehicle_result.is_some(),
                    )
                }
            };

            self.host.log(
                LogLevel::Info,
                &format!(
                    "Ride attachment monitor: status={}, dog=0x{:016X}:0x{:016X}, expected_vehicle=0x{:016X}:0x{:016X}, actual_parent={:?}, {}. No automatic detachment issued.",
                    status,
                    ride.dog.0,
                    ride.dog.1,
                    ride.vehicle.0,
                    ride.vehicle.1,
                    actual_parent,
                    position_details,
                ),
            );

            if let Some(active) = runtime.ride.as_mut() {
                active.last_status_log_frame = frame;
            }
        }
    }

    fn delete_companion_entity(
        &self,
        natives: &pengvin_mod::hooks::Natives,
        dog: EntityRef,
    ) -> bool {
        let exists_before = unsafe { natives.call::<1>(DOES_ENTITY_EXIST, &[dog.0, dog.1]) }
            .map(|result| result[0] != 0);

        match exists_before {
            Some(false) => return true,
            Some(true) => {}
            None => {
                self.host.log(
                    LogLevel::Info,
                    "Dismiss: could not verify whether the dog entity exists.",
                );
                return false;
            }
        }

        let mission_ok =
            unsafe { natives.call_void(SET_ENTITY_AS_MISSION_ENTITY, &[dog.0, dog.1, 1, 1]) };

        // Kerosene's DELETE_PED receives a pointer to its two-cell Entity
        // reference, not the two cells passed as separate native arguments.
        let mut ped_reference = [dog.0, dog.1];
        let ped_pointer = ped_reference.as_mut_ptr() as usize as u64;
        let ped_delete_ok = unsafe { natives.call_void(DELETE_PED, &[ped_pointer]) };

        let after_ped_delete = unsafe { natives.call::<1>(DOES_ENTITY_EXIST, &[dog.0, dog.1]) }
            .map(|result| result[0] != 0);

        let mut entity_delete_ok = false;

        // Match Kerosene's generic DELETE_ENTITY fallback if DELETE_PED
        // did not remove the companion.
        if after_ped_delete != Some(false) {
            let mut entity_reference = [dog.0, dog.1];
            let entity_pointer = entity_reference.as_mut_ptr() as usize as u64;
            entity_delete_ok = unsafe { natives.call_void(DELETE_ENTITY, &[entity_pointer]) };
        }

        let gone = unsafe { natives.call::<1>(DOES_ENTITY_EXIST, &[dog.0, dog.1]) }
            .is_some_and(|result| result[0] == 0);

        self.host.log(
            LogLevel::Info,
            &format!(
                "Dismiss companion 0x{:016X}:0x{:016X}: mission_entity={}, delete_ped={}, delete_entity={}, gone={}",
                dog.0,
                dog.1,
                mission_ok,
                ped_delete_ok,
                entity_delete_ok,
                gone
            ),
        );

        gone
    }

    fn command_scenario(
        &self,
        natives: &pengvin_mod::hooks::Natives,
        dog: EntityRef,
        scenario: u64,
        label: &str,
        frame: u32,
    ) {
        self.command_scenario_checked(natives, dog, scenario, label, frame);
    }

    fn command_scenario_checked(
        &self,
        natives: &pengvin_mod::hooks::Natives,
        dog: EntityRef,
        scenario: u64,
        label: &str,
        frame: u32,
    ) -> bool {
        // Use Kerosene's clear-then-start scenario flow.
        let keep_ok = unsafe { natives.call_void(SET_PED_KEEP_TASK, &[dog.0, dog.1, 1]) };
        let clear_ok = unsafe { natives.call_void(CLEAR_PED_TASKS, &[dog.0, dog.1, 1, 0]) };

        let args = [
            dog.0,
            dog.1,
            scenario,
            0, // duration zero, matching Kerosene's NPC and lab tests
            1, // play enter animation
            0,
            (-1.0f32).to_bits() as u64,
            0,
        ];
        let scenario_ok = unsafe { natives.call_void(TASK_START_SCENARIO_IN_PLACE_HASH, &args) };

        *self
            .scenario_probe
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(ScenarioProbe {
            issued_frame: frame,
            dog,
            scenario,
            label: label.to_owned(),
        });

        self.host.log(
            LogLevel::Info,
            &format!(
                "Scenario {label}: keep_task={keep_ok}, clear_tasks={clear_ok}, native_call={scenario_ok}, hash=0x{scenario:08X}."
            ),
        );

        scenario_ok
    }

    fn tick_scenario_probe(&self, natives: &pengvin_mod::hooks::Natives, frame: u32) {
        // Wait 90 script frames before checking the result.
        let probe = {
            let mut pending = self
                .scenario_probe
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            if pending
                .as_ref()
                .is_some_and(|p| frame.wrapping_sub(p.issued_frame) >= 90)
            {
                pending.take()
            } else {
                None
            }
        };

        let Some(probe) = probe else {
            return;
        };

        let exists = unsafe { natives.call::<1>(DOES_ENTITY_EXIST, &[probe.dog.0, probe.dog.1]) }
            .map(|r| r[0] != 0)
            .unwrap_or(false);

        if !exists {
            self.host.log(
                LogLevel::Info,
                "Scenario diagnostic: dog entity no longer exists.",
            );
            return;
        }

        let using_hash = unsafe {
            natives.call::<1>(
                IS_PED_USING_SCENARIO_HASH,
                &[probe.dog.0, probe.dog.1, probe.scenario],
            )
        }
        .map(|r| r[0] != 0);

        let using_any =
            unsafe { natives.call::<1>(IS_PED_USING_ANY_SCENARIO, &[probe.dog.0, probe.dog.1, 0]) }
                .map(|r| r[0] != 0);

        let active =
            unsafe { natives.call::<1>(IS_PED_ACTIVE_IN_SCENARIO, &[probe.dog.0, probe.dog.1, 0]) }
                .map(|r| r[0] != 0);

        let has_task =
            unsafe { natives.call::<1>(PED_HAS_USE_SCENARIO_TASK, &[probe.dog.0, probe.dog.1]) }
                .map(|r| r[0] != 0);

        let message = format!(
            "Scenario diagnostic {} hash=0x{:08X}: using_hash={:?}, using_any={:?}, active={:?}, has_task={:?}",
            probe.label, probe.scenario, using_hash, using_any, active, has_task,
        );

        self.host.log(LogLevel::Info, &message);
        self.host.toast(&message, 6000);
    }

    fn tick_animal_scenario_scan(
        &self,
        natives: &pengvin_mod::hooks::Natives,
        frame: u32,
        current_dog: Option<EntityRef>,
    ) {
        // Ctrl+Shift+F7 toggles the scanner between running and paused.
        if self.scan_requested.swap(false, Ordering::AcqRel) {
            let mut scanner = self
                .animal_scanner
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            if scanner.active {
                scanner.active = false;
                self.host
                    .toast("Animal scenario scan paused. Ctrl+Shift+F7 resumes.", 3000);
                return;
            }

            let Some(dog) = current_dog else {
                self.host.toast("Spawn your companion first with F8.", 3000);
                return;
            };

            if scanner.dog != Some(dog) {
                scanner.next_index = 0;
                scanner.pending = None;
            }

            if scanner.next_index >= ANIMAL_SCENARIOS.len() {
                scanner.next_index = 0;
                scanner.pending = None;
            }

            scanner.dog = Some(dog);
            scanner.active = true;

            self.host.toast(
                &format!(
                    "Mammal scenario scan started at candidate {} of {}.",
                    scanner.next_index + 1,
                    ANIMAL_SCENARIOS.len(),
                ),
                3500,
            );
        }

        let mut scanner = self
            .animal_scanner
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        if !scanner.active {
            return;
        }

        let Some(dog) = scanner.dog else {
            scanner.active = false;
            return;
        };

        // Give each scenario 90 script frames to become active before checking it.
        if scanner
            .pending
            .as_ref()
            .is_some_and(|p| frame.wrapping_sub(p.issued_frame) < 90)
        {
            return;
        }

        // Check the previous candidate, if one has been issued.
        if let Some(probe) = scanner.pending.take() {
            let using_hash = unsafe {
                natives.call::<1>(
                    IS_PED_USING_SCENARIO_HASH,
                    &[probe.dog.0, probe.dog.1, probe.scenario],
                )
            }
            .map(|r| r[0] != 0);

            let using_any = unsafe {
                natives.call::<1>(IS_PED_USING_ANY_SCENARIO, &[probe.dog.0, probe.dog.1, 0])
            }
            .map(|r| r[0] != 0);

            let active = unsafe {
                natives.call::<1>(IS_PED_ACTIVE_IN_SCENARIO, &[probe.dog.0, probe.dog.1, 0])
            }
            .map(|r| r[0] != 0);

            let has_task = unsafe {
                natives.call::<1>(PED_HAS_USE_SCENARIO_TASK, &[probe.dog.0, probe.dog.1])
            }
            .map(|r| r[0] != 0);

            let recognized = using_hash == Some(true)
                || using_any == Some(true)
                || active == Some(true)
                || has_task == Some(true);

            let completed_index = scanner.next_index;

            self.host.log(
                LogLevel::Info,
                &format!(
                    "Animal scan {}/{} hash=0x{:08X}: exact={:?}, any={:?}, active={:?}, has_task={:?}",
                    completed_index + 1,
                    ANIMAL_SCENARIOS.len(),
                    probe.scenario,
                    using_hash,
                    using_any,
                    active,
                    has_task,
                ),
            );

            scanner.next_index += 1;

            if recognized {
                scanner.active = false;

                self.host.toast(
                    &format!(
                        "GTA VI recognized candidate {}: 0x{:08X}. Observe the dog; Ctrl+Shift+F7 continues.",
                        completed_index + 1,
                        probe.scenario,
                    ),
                    6000,
                );
                return;
            }
        }

        // All candidates have been tested.
        if scanner.next_index >= ANIMAL_SCENARIOS.len() {
            scanner.active = false;
            scanner.next_index = 0;
            scanner.pending = None;

            self.host.log(
                LogLevel::Info,
                "Animal scenario scan completed: no mammal scenario was recognized.",
            );
            self.host
                .toast("Scan complete. No mammal scenario was recognized.", 5000);
            return;
        }

        // Issue exactly one candidate and wait for the next status check.
        let index = scanner.next_index;
        let scenario = ANIMAL_SCENARIOS[index];

        let keep_ok = unsafe { natives.call_void(SET_PED_KEEP_TASK, &[dog.0, dog.1, 1]) };

        let clear_ok = unsafe { natives.call_void(CLEAR_PED_TASKS, &[dog.0, dog.1, 1, 0]) };

        let args = [
            dog.0,
            dog.1,
            scenario,
            0,
            1,
            0,
            (-1.0f32).to_bits() as u64,
            0,
        ];

        let start_ok = unsafe { natives.call_void(TASK_START_SCENARIO_IN_PLACE_HASH, &args) };

        scanner.pending = Some(ScenarioProbe {
            issued_frame: frame,
            dog,
            scenario,
            label: format!("mammal candidate {}", index + 1),
        });

        self.host.log(
            LogLevel::Info,
            &format!(
                "Animal scan trying {}/{} hash=0x{:08X}: keep_task={}, clear_tasks={}, native_call={}",
                index + 1,
                ANIMAL_SCENARIOS.len(),
                scenario,
                keep_ok,
                clear_ok,
                start_ok,
            ),
        );
    }

    fn command_follow(&self, natives: &pengvin_mod::hooks::Natives, dog: EntityRef, slot: usize) {
        let Some(player) = (unsafe { natives.call::<2>(PLAYER_PED_ID, &[]) }) else {
            self.host
                .log(LogLevel::Info, "Follow: could not resolve player ped.");
            self.host
                .toast("Could not find the player character.", 2500);
            return;
        };

        let keep_ok = unsafe { natives.call_void(SET_PED_KEEP_TASK, &[dog.0, dog.1, 1]) };

        // Entity references occupy two cells. Vector3 occupies two cells:
        // x/y in the first cell and z/w in the second.
        let row = (slot / 2) as f32;
        let side = if slot % 2 == 0 { -1.5 } else { 1.5 };
        let rear = -2.0 - row * 1.5;

        let args = [
            dog.0,
            dog.1,
            player[0],
            player[1],
            pack_floats(side, rear),
            pack_floats(0.0, 0.0),
            1.5f32.to_bits() as u64,
            u64::MAX,
            0.75f32.to_bits() as u64,
            1,
            0,
            0,
            0,
            0,
        ];

        let follow_ok = unsafe { natives.call_void(TASK_FOLLOW_TO_OFFSET_OF_ENTITY, &args) };

        if !keep_ok {
            self.host
                .log(LogLevel::Info, "SET_PED_KEEP_TASK invocation failed.");
        }

        if follow_ok {
            self.host.log(LogLevel::Info, "Dog follow task issued.");
        } else {
            self.host.toast("Could not start the follow task.", 2500);
            self.host
                .log(LogLevel::Info, "Follow task native invocation failed.");
        }
    }

    fn command_stay(&self, natives: &pengvin_mod::hooks::Natives, dog: EntityRef) {
        // Capture the dog's position when Stay is commanded.
        let Some(coords) = (unsafe { natives.call::<2>(GET_ENTITY_COORDS, &[dog.0, dog.1, 0]) })
        else {
            self.host
                .toast("Could not read your companion's position.", 2500);
            self.host
                .log(LogLevel::Info, "Stay: GET_ENTITY_COORDS failed.");
            return;
        };

        let x = f32::from_bits(coords[0] as u32);
        let y = f32::from_bits((coords[0] >> 32) as u32);
        let z = f32::from_bits(coords[1] as u32);

        if !x.is_finite() || !y.is_finite() || !z.is_finite() {
            self.host
                .toast("Your companion's position was invalid.", 2500);
            self.host
                .log(LogLevel::Info, "Stay: invalid dog coordinates.");
            return;
        }

        const WAIT_RADIUS: f32 = 2.5;
        const PARAM_P5: f32 = 1.5;
        const PARAM_P6: f32 = 5.0;

        let keep_ok = unsafe { natives.call_void(SET_PED_KEEP_TASK, &[dog.0, dog.1, 1]) };

        // GTA VI layout:
        // Entity (2 cells), Vector3 (2 cells), radius, p5, p6, bool p7.
        // p5 and p6 are experimental values, not confirmed GTA VI semantics.
        let args = [
            dog.0,
            dog.1,
            pack_floats(x, y),
            pack_floats(z, 0.0),
            WAIT_RADIUS.to_bits() as u64,
            PARAM_P5.to_bits() as u64,
            PARAM_P6.to_bits() as u64,
            0,
        ];

        let wander_ok = unsafe { natives.call_void(TASK_WANDER_IN_AREA, &args) };

        if !keep_ok {
            self.host
                .log(LogLevel::Info, "SET_PED_KEEP_TASK invocation failed.");
        }

        if wander_ok {
            self.host.log(
                LogLevel::Info,
                &format!(
                    "Dog area-wander task issued at ({x:.2}, {y:.2}, {z:.2}), radius {WAIT_RADIUS:.1}m."
                ),
            );
        } else {
            self.host
                .toast("Could not start the waiting behaviour.", 2500);
            self.host
                .log(LogLevel::Info, "TASK_WANDER_IN_AREA invocation failed.");
        }
    }

    fn tick_model_loading(
        &self,
        natives: &pengvin_mod::hooks::Natives,
        runtime: &mut Runtime,
        frame: u32,
        started: u32,
        model: u64,
        variant: usize,
    ) {
        let selected_label = dog_variant_display(variant);
        if frame.wrapping_sub(started) > MAX_MODEL_FRAMES {
            unsafe {
                natives.call_void(SET_MODEL_AS_NO_LONGER_NEEDED, &[model]);
            }
            self.host.toast(
                &format!("Timed out loading the {} model.", selected_label),
                3500,
            );
            self.host
                .log(LogLevel::Info, "Dog model loading timed out.");
            return;
        }

        unsafe {
            natives.call_void(REQUEST_MODEL, &[model, 0]);
        }

        let loaded = unsafe {
            natives
                .call::<1>(HAS_MODEL_LOADED, &[model])
                .is_some_and(|r| r[0] != 0)
        };

        if !loaded {
            runtime.phase = SpawnPhase::LoadingModel {
                started,
                model,
                variant,
            };
            return;
        }

        let is_ped = unsafe {
            natives
                .call::<1>(IS_MODEL_A_PED, &[model])
                .is_some_and(|r| r[0] != 0)
        };

        if !is_ped {
            unsafe {
                natives.call_void(SET_MODEL_AS_NO_LONGER_NEEDED, &[model]);
            }
            self.host
                .toast("The selected dog model is not a valid ped.", 3500);
            self.host.log(
                LogLevel::Info,
                "Selected dog model rejected by IS_MODEL_A_PED.",
            );
            return;
        }

        // Read the currently controlled character.
        let Some(player) = (unsafe { natives.call::<2>(PLAYER_PED_ID, &[]) }) else {
            runtime.phase = SpawnPhase::LoadingModel {
                started,
                model,
                variant,
            };
            return;
        };

        if player[0] | player[1] == 0 {
            runtime.phase = SpawnPhase::LoadingModel {
                started,
                model,
                variant,
            };
            return;
        }

        // GET_ENTITY_COORDS returns a 16-byte Vector3 in two result cells.
        let Some(coords) =
            (unsafe { natives.call::<2>(GET_ENTITY_COORDS, &[player[0], player[1], 0]) })
        else {
            runtime.phase = SpawnPhase::LoadingModel {
                started,
                model,
                variant,
            };
            return;
        };

        let Some(heading_result) =
            (unsafe { natives.call::<1>(GET_ENTITY_HEADING, &[player[0], player[1]]) })
        else {
            runtime.phase = SpawnPhase::LoadingModel {
                started,
                model,
                variant,
            };
            return;
        };

        let px = f32::from_bits(coords[0] as u32);
        let py = f32::from_bits((coords[0] >> 32) as u32);
        let pz = f32::from_bits(coords[1] as u32);

        let heading_radians = f32::from_bits(heading_result[0] as u32);

        if !px.is_finite() || !py.is_finite() || !pz.is_finite() || !heading_radians.is_finite() {
            runtime.phase = SpawnPhase::LoadingModel {
                started,
                model,
                variant,
            };
            return;
        }

        // Place each new companion beside the previous row rather than
        // creating the entire pack on one exact coordinate.
        let heading = heading_radians;
        let slot = runtime.dogs.len();
        let row = (slot / 2) as f32;
        let side = if slot % 2 == 0 { -1.25 } else { 1.25 };
        let forward = 3.0 + row * 1.5;

        let x = px + heading.sin() * forward + heading.cos() * side;
        let y = py + heading.cos() * forward - heading.sin() * side;
        let z = pz;
        let dog_heading = heading + std::f32::consts::PI;

        // Look up the task token belonging to the currently executing game script.
        let thread = natives.script_thread();
        let Some(token) = find_ped_task_token(self.host, thread) else {
            runtime.phase = SpawnPhase::LoadingModel {
                started,
                model,
                variant,
            };
            return;
        };

        // Exact 14-cell argument block used by Kerosene's working GTA VI ped creation.
        let args = [
            model,
            pack_floats(x, y),
            pack_floats(z, 0.0),
            dog_heading.to_bits() as u64,
            1,
            0,
            1,
            0,
            0,
            (-15_793_149_i32 as u32) as u64,
            1,
            0,
            0,
            token as u64,
        ];

        let Some([task]) = (unsafe { natives.call::<1>(CREATE_PED_ASYNC, &args) }) else {
            unsafe {
                natives.call_void(SET_MODEL_AS_NO_LONGER_NEEDED, &[model]);
            }
            self.host
                .toast("The game refused the dog creation request.", 3500);
            self.host.log(
                LogLevel::Info,
                "Async ped creation native invocation failed.",
            );
            return;
        };

        if task == 0 {
            unsafe {
                natives.call_void(SET_MODEL_AS_NO_LONGER_NEEDED, &[model]);
            }
            self.host
                .toast("The game returned an empty creation task.", 3500);
            self.host
                .log(LogLevel::Info, "Async ped creation returned a null task.");
            return;
        }

        // Pin the managed task so the garbage collector cannot move it while we poll it.
        let mut holder = Box::new([0u64; 4]);
        let holder_ptr = holder.as_mut_ptr() as usize as u64;
        let pin_address = self.host.title_base() + PIN_RVA;

        let pin_result = unsafe {
            self.host
                .memory()
                .call_win64(pin_address, &[holder_ptr, task])
        };

        if pin_result.is_err() || holder[0] == 0 {
            unsafe {
                natives.call_void(SET_MODEL_AS_NO_LONGER_NEEDED, &[model]);
            }
            self.host
                .toast("Could not pin the dog creation task.", 3500);
            self.host.log(LogLevel::Info, "Strong-handle pin failed.");
            return;
        }

        self.host.log(
            LogLevel::Info,
            &format!(
                "Dog creation task submitted. Task handle: 0x{:08X}",
                holder[0] as u32
            ),
        );

        runtime.phase = SpawnPhase::CreatingPed {
            holder,
            started: frame,
            model,
            variant,
        };
    }

    fn tick_ped_creation(
        &self,
        natives: &pengvin_mod::hooks::Natives,
        runtime: &mut Runtime,
        frame: u32,
        holder: &mut Box<[u64; 4]>,
        started: u32,
        model: u64,
        variant: usize,
    ) {
        let selected_label = dog_variant_display(variant);
        if frame.wrapping_sub(started) > MAX_CREATE_FRAMES {
            // Do not unpin a task that may still be running. Kerosene deliberately
            // leaves timed-out creation tasks pinned because releasing them early
            // can corrupt the game's managed heap.
            unsafe {
                natives.call_void(SET_MODEL_AS_NO_LONGER_NEEDED, &[model]);
            }
            self.host.log(
                LogLevel::Info,
                "Dog creation did not finish within 300 frames; leaving its task pinned.",
            );
            self.host
                .toast("Dog creation timed out. Check the PengVIn log.", 4000);
            return;
        }

        let handle = holder[0] as u32;

        let Some(task_ptr) = resolve_strong_handle(self.host, handle) else {
            runtime.phase = SpawnPhase::CreatingPed {
                holder: std::mem::replace(holder, Box::new([0; 4])),
                started,
                model,
                variant,
            };
            return;
        };

        let Some(task_state) = read_u64(self.host, task_ptr.saturating_add(0x10)) else {
            runtime.phase = SpawnPhase::CreatingPed {
                holder: std::mem::replace(holder, Box::new([0; 4])),
                started,
                model,
                variant,
            };
            return;
        };

        let status = ((task_state >> 16) & 0xFF) as u8;

        if status != 5 {
            runtime.phase = SpawnPhase::CreatingPed {
                holder: std::mem::replace(holder, Box::new([0; 4])),
                started,
                model,
                variant,
            };
            return;
        }

        // The task is complete. Read its error code and 16-byte entity reference.
        let error = read_u64(self.host, task_ptr.saturating_add(0x20)).unwrap_or(1);
        let dog_lo = read_u64(self.host, task_ptr.saturating_add(0x28)).unwrap_or(0);
        let dog_hi = read_u64(self.host, task_ptr.saturating_add(0x30)).unwrap_or(0);

        // Now that the task is complete, it is safe to release the strong handle.
        let unpin_address = self.host.title_base() + UNPIN_RVA;
        let holder_ptr = holder.as_mut_ptr() as usize as u64;

        let unpin_result = unsafe {
            self.host
                .memory()
                .call_win64(unpin_address, &[holder_ptr, 0])
        };

        unsafe {
            natives.call_void(SET_MODEL_AS_NO_LONGER_NEEDED, &[model]);
        }

        if unpin_result.is_err() {
            self.host
                .log(LogLevel::Info, "Warning: task unpin call faulted.");
        }

        if error != 0 || (dog_lo | dog_hi) == 0 {
            self.host.toast(
                &format!("GTA VI refused to create the {}.", selected_label),
                3500,
            );
            self.host.log(
                LogLevel::Info,
                &format!("Ped creation completed with error 0x{error:X}."),
            );
            return;
        }

        // Mark the dog as a mission entity so it is less likely to be cleaned up
        // by the game's ordinary population system.
        const SET_ENTITY_AS_MISSION_ENTITY: u64 = 0xF7D1_A791_23E6_3D77;
        let mission_ok =
            unsafe { natives.call_void(SET_ENTITY_AS_MISSION_ENTITY, &[dog_lo, dog_hi, 1, 1]) };

        if !mission_ok {
            self.host.log(
                LogLevel::Info,
                "SET_ENTITY_AS_MISSION_ENTITY invocation failed.",
            );
        }

        // Kerosene confirms that newly created async peds need this visibility call.
        const SET_ENTITY_VISIBLE: u64 = 0x37B2_7ED0_E86B_4B03;
        let visible_ok = unsafe { natives.call_void(SET_ENTITY_VISIBLE, &[dog_lo, dog_hi, 1]) };

        if !visible_ok {
            self.host
                .log(LogLevel::Info, "SET_ENTITY_VISIBLE invocation failed.");
        }

        if runtime.dogs.len() >= MAX_COMPANIONS {
            self.delete_companion_entity(natives, (dog_lo, dog_hi));
            self.host.toast(
                "The pack filled up before this dog finished spawning.",
                3000,
            );
            return;
        }

        // Use the player's actual relationship group rather than assuming
        // a hard-coded PLAYER / ally group hash.
        match unsafe { natives.call::<2>(PLAYER_PED_ID, &[]) } {
            Some(player) if (player[0] | player[1]) != 0 => {
                let player_group = unsafe {
                    natives.call::<1>(GET_PED_RELATIONSHIP_GROUP_HASH, &[player[0], player[1]])
                };

                match player_group {
                    Some([raw_group]) if raw_group as u32 != 0 => {
                        let group_hash = raw_group as u32 as u64;

                        let previous_active = unsafe {
                            natives.call::<1>(GET_PED_RELATIONSHIP_GROUP_HASH, &[dog_lo, dog_hi])
                        };
                        let previous_default = unsafe {
                            natives.call::<1>(
                                GET_PED_RELATIONSHIP_GROUP_DEFAULT_HASH,
                                &[dog_lo, dog_hi],
                            )
                        };

                        let active_set_called = unsafe {
                            natives.call_void(
                                SET_PED_RELATIONSHIP_GROUP_HASH,
                                &[dog_lo, dog_hi, group_hash],
                            )
                        };
                        let default_set_called = unsafe {
                            natives.call_void(
                                SET_PED_RELATIONSHIP_GROUP_DEFAULT_HASH,
                                &[dog_lo, dog_hi, group_hash],
                            )
                        };

                        let active_after = unsafe {
                            natives.call::<1>(GET_PED_RELATIONSHIP_GROUP_HASH, &[dog_lo, dog_hi])
                        };
                        let default_after = unsafe {
                            natives.call::<1>(
                                GET_PED_RELATIONSHIP_GROUP_DEFAULT_HASH,
                                &[dog_lo, dog_hi],
                            )
                        };

                        let active_verified = active_after == Some([group_hash]);
                        let default_verified = default_after == Some([group_hash]);

                        self.host.log(
                            LogLevel::Info,
                            &format!(
                                "Companion relationship setup: player_group=0x{:08X}, \
                                 dog_before_active={:?}, dog_before_default={:?}, \
                                 active_set_called={}, default_set_called={}, \
                                 dog_after_active={:?}, dog_after_default={:?}, \
                                 verified_active={}, verified_default={}.",
                                group_hash as u32,
                                previous_active,
                                previous_default,
                                active_set_called,
                                default_set_called,
                                active_after,
                                default_after,
                                active_verified,
                                default_verified,
                            ),
                        );
                    }
                    Some(_) => {
                        self.host.log(
                            LogLevel::Info,
                            "Companion relationship setup skipped: player's group hash was zero.",
                        );
                    }
                    None => {
                        self.host.log(
                            LogLevel::Info,
                            "Companion relationship setup failed: player's relationship group could not be read.",
                        );
                    }
                }
            }
            Some(_) => {
                self.host.log(
                    LogLevel::Info,
                    "Companion relationship setup skipped: player ped handle was empty.",
                );
            }
            None => {
                self.host.log(
                    LogLevel::Info,
                    "Companion relationship setup failed: player ped could not be read.",
                );
            }
        }

        runtime.dogs.push(DogCompanion {
            entity: (dog_lo, dog_hi),
            variant,
        });

        self.host.log(
            LogLevel::Info,
            &format!(
                "{} created successfully: entity 0x{:016X}:0x{:016X}; pack size {}/{}",
                selected_label,
                dog_lo,
                dog_hi,
                runtime.dogs.len(),
                MAX_COMPANIONS
            ),
        );

        self.host.toast(
            &format!(
                "Your {} has arrived! Pack: {}/{}",
                selected_label,
                runtime.dogs.len(),
                MAX_COMPANIONS
            ),
            3500,
        );
    }
}

declare_mod!(ViceCityCompanion);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gta_vi_model_hashes_match_known_keys() {
        assert_eq!(model_key("player_story000_00"), 0x6B13B6B43F959856);
        assert_eq!(model_key("crm_dog_shepherdgerman_m_00"), 0x1CFE14F55D98CE23);
    }

    #[test]
    fn pack_roster_pagination_respects_the_ten_dog_limit() {
        assert_eq!(pack_page_count(0), 1);
        assert_eq!(pack_page_count(1), 1);
        assert_eq!(pack_page_count(5), 1);
        assert_eq!(pack_page_count(6), 2);
        assert_eq!(pack_page_count(10), 2);
        assert_eq!(MAX_COMPANIONS, 10);
    }

    #[test]
    fn dog_breed_catalogue_is_complete_and_default_is_preserved() {
        assert_eq!(DOG_BREEDS.len(), 18);
        assert_eq!(DOG_VARIANTS.len(), 46);

        let mut next_variant = 0;
        for breed in DOG_BREEDS {
            assert_eq!(breed.first_variant, next_variant);
            assert!(breed.variant_count > 0);
            next_variant += breed.variant_count;
        }

        assert_eq!(next_variant, DOG_VARIANTS.len());
        assert_eq!(dog_model_hash(default_dog_variant()), DOG_MODEL);
    }

    #[test]
    fn ride_attachment_arguments_match_the_expected_native_layout() {
        let dog = (0x1111, 0x2222);
        let vehicle = (0x3333, 0x4444);

        assert_eq!(
            ride_attachment_args(dog, vehicle),
            [
                0x1111,
                0x2222,
                0x3333,
                0x4444,
                0,
                pack_floats(0.0, RIDE_OFFSET_REAR),
                pack_floats(RIDE_OFFSET_HEIGHT, 0.0),
                pack_floats(0.0, 0.0),
                pack_floats(0.0, 0.0),
                0,
                0,
                0,
                0,
                2,
            ],
        );
    }

    #[test]
    fn vehicle_ped_is_using_arguments_preserve_both_p1_values() {
        let player = (0x1111, 0x2222);

        assert_eq!(
            vehicle_ped_is_using_args(player, false),
            [0x1111, 0x2222, 0],
        );

        assert_eq!(vehicle_ped_is_using_args(player, true), [0x1111, 0x2222, 1],);
    }
}
