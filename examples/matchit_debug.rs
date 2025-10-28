use matchit::Router;

fn main() {
    let mut r: Router<&str> = Router::new();
    // insert a dynamic route and try to match it
    r.insert("/users/:id", "handler_dynamic").unwrap();
    {
        let m = r.at("/users/99").unwrap();
        println!("dynamic matched value: {:?}", m.value);
    }

    // insert a static path to test basic matching
    r.insert("/users/42", "handler_static").unwrap();
    {
        let m2 = r.at("/users/42").unwrap();
        println!("static matched value: {:?}", m2.value);
    }
    // done
}
