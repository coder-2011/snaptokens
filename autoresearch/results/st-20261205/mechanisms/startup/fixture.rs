use std::{path::PathBuf,fs};
use snaptokens::Tokenizer as Snap;
use tokenizers::Tokenizer as Hf;
fn main() -> Result<(),Box<dyn std::error::Error+Send+Sync>> {
 let root=PathBuf::from(std::env::args_os().nth(1).unwrap());
 for (name,body) in [
  ("sparse",r#""vocab":{"a":0,"ab":1},"merges":[]"#),
  ("explicit-unk-out-of-scope",r#""vocab":{"a":0,"ab":1,"[UNK]":2},"unk_token":"[UNK]","merges":[]"#),
  ("all-known-no-merge",r#""vocab":{"a":0,"ab":1,"b":2},"merges":[]"#),
  ("all-known-valid-merge",r#""vocab":{"a":0,"ab":1,"b":2},"merges":[["a","b"]]"#),
  ("sparse-other-merge",r#""vocab":{"a":0,"ab":1,"aa":2},"merges":[["a","a"]]"#),
 ] {
  for ignore in [false,true] {
   let j=root.join(format!("{name}-{ignore}.json"));
   fs::write(&j,format!(r#"{{"model":{{"type":"BPE",{body},"ignore_merges":{ignore}}},"pre_tokenizer":{{"type":"ByteLevel","add_prefix_space":false,"trim_offsets":true,"use_regex":true}}}}"#))?;
   let hf=Hf::from_file(&j)?; let json=Snap::load_file(&j)?; drop(Snap::load_file_with_st_cache(&j)?); let st=Snap::load_file_with_st_cache(j.with_extension("st"))?;
   for text in ["a","ab","b","aab","aba"] {
    let ids=hf.encode(text,false)?.get_ids().to_vec();
    let a=json.encode(text,false).map_err(|e|e.to_string()); let b=st.encode(text,false).map_err(|e|e.to_string());
    println!("{name}\t{ignore}\t{text}\t{ids:?}\t{a:?}\t{b:?}"); assert_eq!(a,b);
   }
  }
 }
 Ok(())
}
