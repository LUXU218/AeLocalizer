use iced_x86::{
    Decoder, DecoderOptions, Instruction, InstructionInfoFactory, Mnemonic, OpAccess, Register,
};

#[derive(Clone, Debug)]
pub struct Decoded {
    pub instruction: Instruction,
    pub mnemonic: String,
    pub bytes: Vec<u8>,
    pub address: u32,
    pub size: u32,
}

impl Decoded {
    pub fn new(instruction: Instruction, bytes: &[u8]) -> Self {
        let size = instruction.len() as u32;
        let address = instruction.ip() as u32;
        let mnemonic = format!("{:?}", instruction.mnemonic()).to_lowercase();
        Self {
            instruction,
            mnemonic,
            bytes: bytes[..size as usize].to_vec(),
            address,
            size,
        }
    }

    pub fn next_ip(&self) -> u32 {
        self.instruction.next_ip() as u32
    }

    pub fn is_call(&self) -> bool {
        matches!(self.instruction.mnemonic(), Mnemonic::Call)
    }

    pub fn is_jump(&self) -> bool {
        matches!(
            self.instruction.mnemonic(),
            Mnemonic::Jmp
                | Mnemonic::Ja
                | Mnemonic::Jae
                | Mnemonic::Jb
                | Mnemonic::Jbe
                | Mnemonic::Jcxz
                | Mnemonic::Je
                | Mnemonic::Jecxz
                | Mnemonic::Jg
                | Mnemonic::Jge
                | Mnemonic::Jl
                | Mnemonic::Jle
                | Mnemonic::Jne
                | Mnemonic::Jno
                | Mnemonic::Jnp
                | Mnemonic::Jns
                | Mnemonic::Jo
                | Mnemonic::Jp
                | Mnemonic::Jrcxz
                | Mnemonic::Js
        )
    }

    pub fn direct_branch_target(&self) -> Option<u32> {
        if self.is_call() || self.is_jump() {
            let target = self.instruction.near_branch_target();
            if target != 0 && !self.instruction.is_invalid() {
                return Some(target as u32);
            }
        }
        None
    }

    pub fn writes_rsp(&self) -> bool {
        let mut factory = InstructionInfoFactory::new();
        let info = factory.info(&self.instruction);
        info.used_registers().iter().any(|reg| {
            reg.register() == Register::RSP
                && matches!(
                    reg.access(),
                    OpAccess::Write | OpAccess::ReadWrite | OpAccess::CondWrite
                )
        })
    }

    /// Capstone-compatible lowercase operand text for the forms the profile
    /// verifiers compare. Unknown shapes degrade to an empty string so a
    /// structural check fails closed instead of matching accidentally.
    pub fn op_str(&self, index: u32) -> String {
        let instruction = &self.instruction;
        if index >= instruction.op_count() {
            return String::new();
        }
        if (self.is_call() || self.is_jump())
            && let Some(target) = self.direct_branch_target()
        {
            return format!("{:#x}", target);
        }
        format_operand(&self.instruction, index, &self.mnemonic)
    }

    pub fn text(&self) -> String {
        let operands = (0..self.instruction.op_count())
            .map(|index| self.op_str(index))
            .collect::<Vec<_>>()
            .join(", ");
        if operands.is_empty() {
            self.mnemonic.clone()
        } else {
            format!("{} {}", self.mnemonic, operands)
        }
    }

    pub fn reg_operand(&self, index: u32) -> Option<Register> {
        if index >= self.instruction.op_count() {
            return None;
        }
        if !matches!(self.instruction.op_kind(index), iced_x86::OpKind::Register) {
            return None;
        }
        Some(self.instruction.op_register(index))
    }
}

pub fn decode(bytes: &[u8], ip: u32) -> Vec<Decoded> {
    let mut decoder = Decoder::with_ip(64, bytes, ip as u64, DecoderOptions::NONE);
    let mut out = Vec::new();
    let mut instruction = Instruction::default();
    while decoder.can_decode() {
        let start = decoder.position();
        decoder.decode_out(&mut instruction);
        if instruction.is_invalid() {
            break;
        }
        out.push(Decoded::new(instruction, &bytes[start..]));
    }
    out
}

pub fn format_operand(instruction: &Instruction, index: u32, mnemonic: &str) -> String {
    use iced_x86::OpKind;
    match instruction.op_kind(index) {
        OpKind::Register => register_name(instruction.op_register(index)),
        OpKind::NearBranch16 | OpKind::NearBranch32 | OpKind::NearBranch64 => {
            format!("{:#x}", instruction.near_branch_target())
        }
        OpKind::FarBranch16 | OpKind::FarBranch32 => {
            format!("{:#x}", instruction.far_branch_selector())
        }
        OpKind::Immediate8
        | OpKind::Immediate8_2nd
        | OpKind::Immediate16
        | OpKind::Immediate32
        | OpKind::Immediate64
        | OpKind::Immediate8to16
        | OpKind::Immediate8to32
        | OpKind::Immediate8to64
        | OpKind::Immediate32to64 => {
            let value = instruction.immediate(index);
            if value < 10 {
                value.to_string()
            } else {
                format!("{value:#x}")
            }
        }
        OpKind::Memory => {
            let memory = instruction.memory_base();
            let mut out = String::new();
            if mnemonic != "lea" {
                let size = instruction.memory_size().size();
                let label = match size {
                    1 => "byte ptr ",
                    2 => "word ptr ",
                    4 => "dword ptr ",
                    6 => "fword ptr ",
                    8 => "qword ptr ",
                    10 => "tbyte ptr ",
                    16 => "xmmword ptr ",
                    32 => "ymmword ptr ",
                    64 => "zmmword ptr ",
                    _ => "",
                };
                out.push_str(label);
            }
            out.push('[');
            let mut parts: Vec<String> = Vec::new();
            if instruction.memory_segment() != Register::None
                && !matches!(
                    instruction.memory_segment(),
                    Register::CS | Register::DS | Register::ES | Register::SS
                )
            {
                parts.push(register_name(instruction.memory_segment()));
            }
            if memory != Register::None {
                parts.push(register_name(memory));
            }
            let index_reg = instruction.memory_index();
            if index_reg != Register::None {
                let scale = instruction.memory_index_scale();
                parts.push(if scale == 1 {
                    register_name(index_reg)
                } else {
                    format!("{}*{}", register_name(index_reg), scale)
                });
            }
            let displacement = instruction.memory_displacement64() as i64;
            if displacement != 0 || parts.is_empty() {
                if displacement < 0 {
                    parts.push(format!("- {:#x}", displacement.unsigned_abs()));
                } else {
                    parts.push(format!("{:#x}", displacement));
                }
            }
            out.push_str(&parts.join(" + "));
            out.push(']');
            out
        }
        _ => String::new(),
    }
}

fn register_name(register: Register) -> String {
    let name = format!("{register:?}").to_lowercase();
    match name.as_str() {
        "rip" => "rip".to_owned(),
        "rsp" => "rsp".to_owned(),
        other => other.to_owned(),
    }
}
